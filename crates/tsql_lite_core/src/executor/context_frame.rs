use std::collections::{HashMap, HashSet};

use crate::executor::context::{FrameState, SessionStateRefs};
use crate::executor::string_norm::{normalize_identifier, strip_dbo_prefix};

impl FrameState {
    pub fn fork(&self) -> Self {
        self.clone()
    }

    pub fn enter_scope<'a>(&mut self, session: &mut SessionStateRefs<'a>) {
        self.scope_vars.push(vec![]);
        self.table_vars.push(HashMap::new());
        self.readonly_table_vars.push(HashSet::new());
        session.identity_stack.push(None);
    }

    pub fn leave_scope_collect_table_vars<'a>(
        &mut self,
        session: &mut SessionStateRefs<'a>,
    ) -> Vec<String> {
        if let Some(vars) = self.scope_vars.pop() {
            for name in vars {
                session.variables.remove(&name);
            }
        }

        let mut dropped_physical = Vec::new();
        let readonly_in_scope = if self.readonly_table_vars.len() > 1 {
            self.readonly_table_vars.pop().unwrap_or_default()
        } else {
            HashSet::new()
        };
        if self.table_vars.len() > 1 {
            if let Some(scope) = self.table_vars.pop() {
                for (logical, physical) in scope {
                    let is_borrowed_tvp = readonly_in_scope.contains(&logical);
                    let owned_by_outer = self
                        .table_vars
                        .iter()
                        .any(|outer| outer.values().any(|p| p.eq_ignore_ascii_case(&physical)));
                    if !is_borrowed_tvp && !owned_by_outer {
                        dropped_physical.push(physical.clone());
                    }
                    if session
                        .var_map
                        .get(&logical)
                        .map(|current| current.eq_ignore_ascii_case(&physical))
                        .unwrap_or(false)
                    {
                        let mut restored: Option<String> = None;
                        for outer in self.table_vars.iter().rev() {
                            if let Some(mapped) = outer.get(&logical) {
                                restored = Some(mapped.clone());
                                break;
                            }
                        }
                        if let Some(mapped) = restored {
                            session.var_map.insert(logical.clone(), mapped);
                        } else {
                            session.var_map.remove(&logical);
                        }
                    }
                }
            }
        }
        if session.identity_stack.len() > 1 {
            let pop_len = session.identity_stack.len();
            if let Some(val) = session.identity_stack.pop() {
                // Only propagate back when exiting the top-level batch (2 -> 1) into the
                // session root. Child scopes (procedures, triggers, UDFs, TVFs, dynamic SQL)
                // isolate their own SCOPE_IDENTITY().
                if pop_len == 2 {
                    if let Some(last) = session.identity_stack.last_mut() {
                        if val.is_some() {
                            *last = val;
                        }
                    }
                }
            }
        }
        dropped_physical
    }

    pub fn pop_module_temp_tables<'a>(
        &mut self,
        session: &mut SessionStateRefs<'a>,
    ) -> Vec<String> {
        let mut dropped = Vec::new();
        if self.scoped_temp_tables.len() > 1 {
            if let Some(temps) = self.scoped_temp_tables.pop() {
                for (norm_logical, prev_physical, physical) in temps.into_iter().rev() {
                    let current_matches_or_dropped = match session.temp_map.get(&norm_logical) {
                        Some(cur) => cur.eq_ignore_ascii_case(&physical),
                        None => true,
                    };
                    if current_matches_or_dropped {
                        if let Some(prev) = prev_physical {
                            session.temp_map.insert(norm_logical, prev);
                        } else {
                            session.temp_map.remove(&norm_logical);
                        }
                    }
                    dropped.push(physical);
                }
            }
        }
        dropped
    }

    pub fn register_declared_var(&mut self, name: &str) {
        if let Some(scope) = self.scope_vars.last_mut() {
            scope.push(name.to_ascii_uppercase());
        }
    }

    pub fn register_temp_table<'a>(
        &mut self,
        session: &mut SessionStateRefs<'a>,
        session_id: u64,
        logical_name: &str,
    ) -> String {
        let norm = normalize_identifier(logical_name);
        let is_global = logical_name.starts_with("##");
        let base = logical_name.trim_start_matches('#');
        let scoped_base = if is_global {
            base.to_string()
        } else {
            format!("{base}_s{session_id}")
        };
        if self.scoped_temp_tables.len() > 1 {
            if let Some(scope) = self.scoped_temp_tables.last() {
                if let Some((_, _, existing_phys)) = scope.iter().rev().find(|(n, _, _)| n == &norm)
                {
                    if session
                        .temp_map
                        .get(&norm)
                        .is_some_and(|cur| cur.eq_ignore_ascii_case(existing_phys))
                    {
                        return existing_phys.clone();
                    }
                }
            }
            *session.var_counter += 1;
            let physical = format!("__temp_{}_{}", scoped_base, *session.var_counter);
            let prev = session.temp_map.insert(norm.clone(), physical.clone());
            if let Some(scope) = self.scoped_temp_tables.last_mut() {
                scope.push((norm, prev, physical.clone()));
            }
            physical
        } else if !session.extras.host_temp_scopes.is_empty() {
            if let Some(scope) = session.extras.host_temp_scopes.last() {
                if let Some((_, _, existing_phys)) = scope.iter().rev().find(|(n, _, _)| n == &norm)
                {
                    if session
                        .temp_map
                        .get(&norm)
                        .is_some_and(|cur| cur.eq_ignore_ascii_case(existing_phys))
                    {
                        return existing_phys.clone();
                    }
                }
            }
            *session.var_counter += 1;
            let physical = format!("__temp_{}_{}", scoped_base, *session.var_counter);
            let prev = session.temp_map.insert(norm.clone(), physical.clone());
            if let Some(scope) = session.extras.host_temp_scopes.last_mut() {
                scope.push((norm, prev, physical.clone()));
            }
            physical
        } else {
            let physical = format!("__temp_{}", scoped_base);
            session.temp_map.insert(norm, physical.clone());
            physical
        }
    }

    pub fn register_table_var<'a>(
        &mut self,
        session: &mut SessionStateRefs<'a>,
        logical_name: &str,
        physical_name: &str,
    ) {
        if let Some(scope) = self.table_vars.last_mut() {
            scope.insert(
                normalize_identifier(logical_name),
                physical_name.to_string(),
            );
        }
        session.var_map.insert(
            normalize_identifier(logical_name),
            physical_name.to_string(),
        );
    }

    pub fn mark_table_var_readonly(&mut self, logical_name: &str) {
        if let Some(scope) = self.readonly_table_vars.last_mut() {
            scope.insert(normalize_identifier(logical_name));
        }
    }

    pub fn is_readonly_table_var(&self, logical_name: &str) -> bool {
        let upper = normalize_identifier(strip_dbo_prefix(logical_name));
        self.readonly_table_vars
            .iter()
            .rev()
            .any(|scope| scope.contains(&upper))
    }

    pub fn resolve_table_name<'a>(
        &self,
        session: &SessionStateRefs<'a>,
        logical: &str,
    ) -> Option<String> {
        let upper = normalize_identifier(strip_dbo_prefix(logical));

        if let Some(mapped) = session.temp_map.get(&upper) {
            return Some(mapped.clone());
        }

        for scope in self.table_vars.iter().rev() {
            if let Some(name) = scope.get(&upper) {
                return Some(name.clone());
            }
        }
        if let Some(name) = session.var_map.get(&upper) {
            return Some(name.clone());
        }

        None
    }
}
