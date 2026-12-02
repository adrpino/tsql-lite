use super::*;
use crate::executor::string_norm::normalize_identifier;

impl ObjectResolver for CatalogImpl {
    fn object_id(&self, schema: &str, name: &str) -> Option<i32> {
        self.object_id_of_type(schema, name, None)
    }

    fn object_id_of_type(
        &self,
        schema: &str,
        name: &str,
        object_type: Option<&str>,
    ) -> Option<i32> {
        let normalized_type = object_type.map(|t| t.trim().to_ascii_uppercase());
        match normalized_type.as_deref() {
            None => {
                if let Some(table) = self.find_table(schema, name) {
                    return Some(table.id as i32);
                }
                if let Some(schema_id) = self.get_schema_id(schema) {
                    if let Some(idx) = self
                        .indexes
                        .iter()
                        .find(|i| i.schema_id == schema_id && i.name.eq_ignore_ascii_case(name))
                    {
                        return Some(idx.id as i32);
                    }
                }
                if let Some(routine) = self.find_routine(schema, name) {
                    return Some(routine.object_id);
                }
                if let Some(view) = self.find_view(schema, name) {
                    return Some(view.object_id);
                }
                if let Some(seq) = self.find_sequence(schema, name) {
                    return Some(seq.object_id);
                }
                if let Some(syn) = self.find_synonym(schema, name) {
                    return Some(syn.object_id);
                }
                if let Some(policy) = self.security_policies.iter().find(|p| {
                    p.schema.eq_ignore_ascii_case(schema) && p.name.eq_ignore_ascii_case(name)
                }) {
                    return Some(policy.object_id);
                }
                self.triggers
                    .get(&(normalize_identifier(schema), normalize_identifier(name)))
                    .map(|t| t.object_id)
            }
            Some("U") => self.find_table(schema, name).map(|t| t.id as i32),
            Some("V") => self.find_view(schema, name).map(|v| v.object_id),
            Some("P") | Some("PC") => self
                .find_routine(schema, name)
                .filter(|r| matches!(r.kind, RoutineKind::Procedure { .. }))
                .map(|r| r.object_id),
            Some(code @ ("FN" | "IF" | "TF")) => self
                .find_routine(schema, name)
                .filter(|r| r.kind.sql_type_code() == code)
                .map(|r| r.object_id),
            Some("TR") => self
                .triggers
                .get(&(normalize_identifier(schema), normalize_identifier(name)))
                .map(|t| t.object_id),
            Some("SO") => self.find_sequence(schema, name).map(|s| s.object_id),
            Some("SN") => self.find_synonym(schema, name).map(|s| s.object_id),
            Some("SP") => self
                .security_policies
                .iter()
                .find(|p| {
                    p.schema.eq_ignore_ascii_case(schema) && p.name.eq_ignore_ascii_case(name)
                })
                .map(|p| p.object_id),
            Some(_) => None,
        }
    }
}
