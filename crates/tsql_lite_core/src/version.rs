use std::fmt;
use std::str::FromStr;

use crate::error::DbError;

/// Target Microsoft SQL Server engine version emulated by a `tsql-lite` instance.
///
/// Controls:
/// - Instance identity (`@@VERSION`, `SERVERPROPERTY('PRODUCTVERSION')`,
///   `SERVERPROPERTY('PRODUCTMAJORVERSION')`, and `sp_server_info` `DBMS_VER`).
/// - Maximum valid database `COMPATIBILITY_LEVEL` (`Msg 15048` on `ALTER DATABASE`).
/// - Availability of server-version-exclusive built-in functions, TVFs, and overloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum SqlServerVersion {
    /// SQL Server 2019 (15.0, max compatibility level 150).
    Sql2019 = 150,
    /// SQL Server 2022 (16.0, max compatibility level 160). Default.
    #[default]
    Sql2022 = 160,
    /// SQL Server 2025 (17.0, max compatibility level 170).
    Sql2025 = 170,
}

impl SqlServerVersion {
    #[inline]
    pub const fn max_compat_level(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn major_num(self) -> u8 {
        match self {
            Self::Sql2019 => 15,
            Self::Sql2022 => 16,
            Self::Sql2025 => 17,
        }
    }

    #[inline]
    pub const fn minor_num(self) -> u8 {
        0
    }

    #[inline]
    pub const fn build_num(self) -> u16 {
        match self {
            Self::Sql2019 => 2000,
            Self::Sql2022 | Self::Sql2025 => 1000,
        }
    }

    #[inline]
    pub const fn revision_num(self) -> u8 {
        match self {
            Self::Sql2019 => 5,
            Self::Sql2022 => 6,
            Self::Sql2025 => 0,
        }
    }

    /// Packed integer returned by `@@MICROSOFTVERSION`: `(major << 24) | (minor << 16) | build`.
    #[inline]
    pub const fn microsoft_version(self) -> i32 {
        (((self.major_num() as u32) << 24)
            | ((self.minor_num() as u32) << 16)
            | (self.build_num() as u32)) as i32
    }

    /// Packed integer returned by `xp_msver` `ProductVersion` `Internal_Value`: `(major << 16) | minor`.
    #[inline]
    pub const fn msver_internal_product_version(self) -> i32 {
        (((self.major_num() as u32) << 16) | (self.minor_num() as u32)) as i32
    }

    /// Internal database version reported by `DATABASEPROPERTYEX(db, 'Version')`,
    /// `sys.sysdatabases.version`, and `sp_helpdb`.
    #[inline]
    pub const fn internal_db_version(self) -> i32 {
        match self {
            Self::Sql2019 => 904,
            Self::Sql2022 => 957,
            Self::Sql2025 => 998,
        }
    }

    #[inline]
    pub const fn edition(self) -> &'static str {
        match self {
            Self::Sql2019 | Self::Sql2022 => "Developer Edition (64-bit)",
            Self::Sql2025 => "Enterprise Developer Edition (64-bit)",
        }
    }

    #[inline]
    pub const fn resource_version(self) -> &'static str {
        match self {
            Self::Sql2019 => "15.00.2000",
            Self::Sql2022 => "16.00.1000",
            Self::Sql2025 => "17.00.1000",
        }
    }

    #[inline]
    pub const fn file_version(self) -> &'static str {
        match self {
            Self::Sql2019 => "2019.0150.2000.05",
            Self::Sql2022 => "2022.0160.1000.06",
            Self::Sql2025 => "2025.0170.1000.00",
        }
    }

    #[inline]
    pub const fn major_version(self) -> &'static str {
        match self {
            Self::Sql2019 => "15",
            Self::Sql2022 => "16",
            Self::Sql2025 => "17",
        }
    }

    #[inline]
    pub const fn product_version(self) -> &'static str {
        match self {
            Self::Sql2019 => "15.0.2000.5",
            Self::Sql2022 => "16.0.1000.6",
            Self::Sql2025 => "17.0.1000.0",
        }
    }

    #[inline]
    pub const fn product_build(self) -> &'static str {
        match self {
            Self::Sql2019 => "2000",
            Self::Sql2022 | Self::Sql2025 => "1000",
        }
    }

    #[inline]
    pub const fn version_string(self) -> &'static str {
        match self {
            Self::Sql2019 => "Microsoft SQL Server 2019 (RTM) - 15.0.2000.5 (tsql_lite emulator)",
            Self::Sql2022 => "Microsoft SQL Server 2022 (RTM) - 16.0.1000.6 (tsql_lite emulator)",
            Self::Sql2025 => "Microsoft SQL Server 2025 (RTM) - 17.0.1000.0 (tsql_lite emulator)",
        }
    }

    #[inline]
    pub const fn dbms_ver(self) -> &'static str {
        match self {
            Self::Sql2019 => "Microsoft SQL Server 2019 - 15.0.2000.5",
            Self::Sql2022 => "Microsoft SQL Server 2022 - 16.0.1000.6",
            Self::Sql2025 => "Microsoft SQL Server 2025 - 17.0.1000.0",
        }
    }

    #[inline]
    pub const fn allowed_compat_levels(self) -> &'static [u8] {
        match self {
            Self::Sql2019 => &[100, 110, 120, 130, 140, 150],
            Self::Sql2022 => &[100, 110, 120, 130, 140, 150, 160],
            Self::Sql2025 => &[100, 110, 120, 130, 140, 150, 160, 170],
        }
    }

    #[inline]
    pub fn is_valid_compat_level(self, level: u8) -> bool {
        self.allowed_compat_levels().contains(&level)
    }

    pub fn msg_15048(self) -> DbError {
        let message = match self {
            Self::Sql2019 => {
                "Valid values of the database compatibility level are 100, 110, 120, 130, 140 or 150."
            }
            Self::Sql2022 => {
                "Valid values of the database compatibility level are 100, 110, 120, 130, 140, 150 or 160."
            }
            Self::Sql2025 => {
                "Valid values of the database compatibility level are 100, 110, 120, 130, 140, 150, 160 or 170."
            }
        };
        DbError::Custom {
            class: 16,
            number: 15048,
            message: message.to_string(),
        }
    }

    pub fn msg_195(func_name: &str) -> DbError {
        DbError::Custom {
            class: 15,
            number: 195,
            message: format!("'{}' is not a recognized built-in function name.", func_name),
        }
    }
}

impl fmt::Display for SqlServerVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql2019 => f.write_str("2019"),
            Self::Sql2022 => f.write_str("2022"),
            Self::Sql2025 => f.write_str("2025"),
        }
    }
}

impl FromStr for SqlServerVersion {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "2019" | "sql2019" | "15" | "150" => Ok(Self::Sql2019),
            "2022" | "sql2022" | "16" | "160" => Ok(Self::Sql2022),
            "2025" | "sql2025" | "17" | "170" => Ok(Self::Sql2025),
            other => Err(format!(
                "invalid SQL Server version '{}' (expected 2019, 2022, or 2025)",
                other
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_versions() {
        assert_eq!("2019".parse::<SqlServerVersion>().unwrap(), SqlServerVersion::Sql2019);
        assert_eq!("15".parse::<SqlServerVersion>().unwrap(), SqlServerVersion::Sql2019);
        assert_eq!("150".parse::<SqlServerVersion>().unwrap(), SqlServerVersion::Sql2019);
        assert_eq!("2022".parse::<SqlServerVersion>().unwrap(), SqlServerVersion::Sql2022);
        assert_eq!("160".parse::<SqlServerVersion>().unwrap(), SqlServerVersion::Sql2022);
        assert_eq!("2025".parse::<SqlServerVersion>().unwrap(), SqlServerVersion::Sql2025);
        assert_eq!("170".parse::<SqlServerVersion>().unwrap(), SqlServerVersion::Sql2025);
        assert!("2017".parse::<SqlServerVersion>().is_err());
        assert_eq!(SqlServerVersion::default(), SqlServerVersion::Sql2022);
        assert_eq!(SqlServerVersion::Sql2019.to_string(), "2019");
        assert!(SqlServerVersion::Sql2019.is_valid_compat_level(150));
        assert!(!SqlServerVersion::Sql2019.is_valid_compat_level(160));
        assert!(SqlServerVersion::Sql2022.is_valid_compat_level(160));
        assert!(!SqlServerVersion::Sql2022.is_valid_compat_level(170));
        assert!(SqlServerVersion::Sql2025.is_valid_compat_level(170));
    }
}
