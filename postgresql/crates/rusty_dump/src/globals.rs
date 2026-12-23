//! Cluster-wide objects rendered by `pg_dumpall`.
//!
//! Roles, memberships, tablespaces and database-level settings are collected
//! from the catalog by the binary and rendered here. Passwords are only
//! emitted when the stored value is a SCRAM verifier; plaintext or unsupported
//! values are dropped, and `--no-role-passwords` drops all of them.

use crate::DumpError;
use crate::emit;
use crate::quote::{quote_ident, quote_literal};

/// A role and its attributes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Role {
    /// Role name.
    pub name: String,
    /// `rolsuper`.
    pub superuser: bool,
    /// `rolinherit`.
    pub inherit: bool,
    /// `rolcreaterole`.
    pub create_role: bool,
    /// `rolcreatedb`.
    pub create_db: bool,
    /// `rolcanlogin`.
    pub can_login: bool,
    /// `rolreplication`.
    pub replication: bool,
    /// `rolbypassrls`.
    pub bypass_rls: bool,
    /// `rolconnlimit`.
    pub connection_limit: i32,
    /// `rolpassword`, as stored.
    pub password: Option<String>,
}

impl Role {
    /// The password to emit, if any.
    ///
    /// Only SCRAM verifiers are returned. Plaintext values and other hash
    /// forms are never written to the dump.
    pub fn password_for_dump(&self, include_passwords: bool) -> Option<&str> {
        if !include_passwords {
            return None;
        }
        self.password
            .as_deref()
            .filter(|password| password.starts_with("SCRAM-SHA-256$"))
    }

    /// The `CREATE ROLE` statement.
    pub fn create_sql(&self, include_passwords: bool) -> String {
        let mut clauses = Vec::new();
        for (value, name) in [
            (self.superuser, "SUPERUSER"),
            (self.inherit, "INHERIT"),
            (self.create_role, "CREATEROLE"),
            (self.create_db, "CREATEDB"),
            (self.can_login, "LOGIN"),
            (self.replication, "REPLICATION"),
            (self.bypass_rls, "BYPASSRLS"),
        ] {
            clauses.push(if value {
                name.to_owned()
            } else {
                format!("NO{name}")
            });
        }
        clauses.push(format!("CONNECTION LIMIT {}", self.connection_limit));
        if let Some(password) = self.password_for_dump(include_passwords) {
            clauses.push(format!("PASSWORD {}", quote_literal(password)));
        }
        format!(
            "CREATE ROLE {} WITH {};\n",
            quote_ident(&self.name),
            clauses.join(" ")
        )
    }

    /// The `DROP ROLE` statement.
    pub fn drop_sql(&self, if_exists: bool) -> String {
        if if_exists {
            format!("DROP ROLE IF EXISTS {};\n", quote_ident(&self.name))
        } else {
            format!("DROP ROLE {};\n", quote_ident(&self.name))
        }
    }
}

/// A role membership.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Membership {
    /// Granted role.
    pub role: String,
    /// Member role.
    pub member: String,
    /// Whether the member can grant the role onward.
    pub admin: bool,
}

/// The `GRANT` statement for a membership.
pub fn membership_sql(membership: &Membership) -> String {
    format!(
        "GRANT {} TO {}{};\n",
        quote_ident(&membership.role),
        quote_ident(&membership.member),
        if membership.admin {
            " WITH ADMIN OPTION"
        } else {
            ""
        }
    )
}

/// A tablespace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tablespace {
    /// Tablespace name.
    pub name: String,
    /// Owner role.
    pub owner: String,
    /// Filesystem location.
    pub location: String,
    /// `spcoptions`, already in `key=value` form.
    pub options: Vec<String>,
}

impl Tablespace {
    /// The `CREATE TABLESPACE` statement.
    pub fn create_sql(&self) -> String {
        let mut sql = format!(
            "CREATE TABLESPACE {} OWNER {} LOCATION {}",
            quote_ident(&self.name),
            quote_ident(&self.owner),
            quote_literal(&self.location)
        );
        if !self.options.is_empty() {
            sql.push_str(&format!(" WITH ({})", self.options.join(", ")));
        }
        sql.push_str(";\n");
        sql
    }

    /// The `DROP TABLESPACE` statement.
    pub fn drop_sql(&self, if_exists: bool) -> String {
        if if_exists {
            format!("DROP TABLESPACE IF EXISTS {};\n", quote_ident(&self.name))
        } else {
            format!("DROP TABLESPACE {};\n", quote_ident(&self.name))
        }
    }
}

/// Database-level ownership, ACL and settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DatabaseGlobals {
    /// Database name.
    pub name: String,
    /// Server encoding name.
    pub encoding: String,
    /// Owner role.
    pub owner: String,
    /// ACL items.
    pub acl: Vec<String>,
    /// Session settings as `name=value` strings.
    pub settings: Vec<String>,
}

impl DatabaseGlobals {
    /// The `CREATE DATABASE` statement.
    pub fn create_sql(&self) -> String {
        format!(
            "CREATE DATABASE {} WITH TEMPLATE = template0 ENCODING = {};\n",
            quote_ident(&self.name),
            quote_literal(&self.encoding)
        )
    }

    /// The `DROP DATABASE` statement.
    pub fn drop_sql(&self, if_exists: bool) -> String {
        if if_exists {
            format!("DROP DATABASE IF EXISTS {};\n", quote_ident(&self.name))
        } else {
            format!("DROP DATABASE {};\n", quote_ident(&self.name))
        }
    }

    /// The `\connect` line.
    pub fn connect_sql(&self) -> String {
        format!("\\connect {}\n", quote_ident(&self.name))
    }

    /// Owner, ACL and settings statements.
    ///
    /// # Errors
    ///
    /// Returns an error if ACL rendering fails.
    pub fn alter_sql(&self, no_owner: bool, no_acl: bool) -> Result<String, DumpError> {
        let quoted = quote_ident(&self.name);
        let mut out = String::new();
        if !no_owner && !self.owner.is_empty() {
            out.push_str(&format!(
                "ALTER DATABASE {quoted} OWNER TO {};\n",
                quote_ident(&self.owner)
            ));
        }
        if !no_acl {
            let mut acl = Vec::new();
            emit::write_database_acl(&mut acl, &quoted, &self.acl)?;
            out.push_str(&String::from_utf8_lossy(&acl));
        }
        for setting in &self.settings {
            let Some((name, value)) = setting.split_once('=') else {
                continue;
            };
            out.push_str(&format!(
                "ALTER DATABASE {quoted} SET {name} = {};\n",
                quote_literal(value)
            ));
        }
        Ok(out)
    }
}

/// Selection for [`render_globals`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlobalsOptions {
    /// Emit drops first.
    pub clean: bool,
    /// Add `IF EXISTS` to drops.
    pub if_exists: bool,
    /// Emit SCRAM password verifiers.
    pub include_passwords: bool,
    /// Leave out owner changes.
    pub no_owner: bool,
    /// Leave out privilege changes.
    pub no_acl: bool,
}

/// Renders the globals section.
///
/// # Errors
///
/// Returns an error if database ACL rendering fails.
pub fn render_globals(
    roles: &[Role],
    memberships: &[Membership],
    tablespaces: &[Tablespace],
    databases: &[DatabaseGlobals],
    options: &GlobalsOptions,
) -> Result<String, DumpError> {
    let mut out = String::new();
    if options.clean {
        for database in databases.iter().rev() {
            out.push_str(&database.drop_sql(options.if_exists));
        }
        for tablespace in tablespaces.iter().rev() {
            out.push_str(&tablespace.drop_sql(options.if_exists));
        }
        for role in roles.iter().rev() {
            out.push_str(&role.drop_sql(options.if_exists));
        }
        out.push('\n');
    }
    for role in roles {
        out.push_str(&role.create_sql(options.include_passwords));
    }
    for membership in memberships {
        out.push_str(&membership_sql(membership));
    }
    for tablespace in tablespaces {
        out.push_str(&tablespace.create_sql());
    }
    for database in databases {
        out.push_str(&database.alter_sql(options.no_owner, options.no_acl)?);
    }
    Ok(out)
}

/// Names of databases that accept connections, in dump order.
pub fn database_names<I>(rows: I) -> Vec<String>
where
    I: IntoIterator<Item = (String, bool, bool)>,
{
    let mut names: Vec<String> = rows
        .into_iter()
        .filter(|(_, allow_connections, is_template)| *allow_connections && !*is_template)
        .map(|(name, _, _)| name)
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role() -> Role {
        Role {
            name: "alice".to_owned(),
            inherit: true,
            can_login: true,
            connection_limit: 5,
            password: Some("SCRAM-SHA-256$4096:c2FsdA==$c3RvcmVk:cHJvb2Y=".to_owned()),
            ..Role::default()
        }
    }

    #[test]
    fn roles_render_all_attributes() {
        let sql = role().create_sql(true);
        assert!(sql.starts_with("CREATE ROLE \"alice\" WITH NOSUPERUSER INHERIT"));
        assert!(sql.contains("LOGIN"));
        assert!(sql.contains("CONNECTION LIMIT 5"));
        assert!(sql.contains("PASSWORD 'SCRAM-SHA-256$"));
    }

    #[test]
    fn scram_verifiers_are_kept_only_when_requested() {
        let role = role();
        assert!(role.password_for_dump(true).is_some());
        assert!(role.password_for_dump(false).is_none());
        assert!(!role.create_sql(false).contains("PASSWORD"));
    }

    #[test]
    fn plaintext_passwords_are_redacted() {
        let mut role = role();
        role.password = Some("hunter2".to_owned());
        assert!(role.password_for_dump(true).is_none());
        assert!(!role.create_sql(true).contains("hunter2"));
    }

    #[test]
    fn md5_passwords_are_redacted() {
        let mut role = role();
        role.password = Some("md5abcdef".to_owned());
        assert!(role.password_for_dump(true).is_none());
    }

    #[test]
    fn memberships_render_admin_option() {
        let membership = Membership {
            role: "admins".to_owned(),
            member: "alice".to_owned(),
            admin: true,
        };
        assert_eq!(
            membership_sql(&membership),
            "GRANT \"admins\" TO \"alice\" WITH ADMIN OPTION;\n"
        );
    }

    #[test]
    fn tablespaces_render_owner_location_and_options() {
        let tablespace = Tablespace {
            name: "fast".to_owned(),
            owner: "alice".to_owned(),
            location: "/mnt/fast".to_owned(),
            options: vec!["random_page_cost=1.1".to_owned()],
        };
        assert_eq!(
            tablespace.create_sql(),
            "CREATE TABLESPACE \"fast\" OWNER \"alice\" LOCATION '/mnt/fast' WITH (random_page_cost=1.1);\n"
        );
        assert!(tablespace.drop_sql(true).contains("IF EXISTS"));
    }

    #[test]
    fn databases_render_owner_acl_and_settings() {
        let database = DatabaseGlobals {
            name: "app".to_owned(),
            encoding: "UTF8".to_owned(),
            owner: "alice".to_owned(),
            acl: vec!["alice=CTc/alice".to_owned()],
            settings: vec!["search_path=public".to_owned()],
        };
        assert_eq!(
            database.create_sql(),
            "CREATE DATABASE \"app\" WITH TEMPLATE = template0 ENCODING = 'UTF8';\n"
        );
        assert_eq!(database.connect_sql(), "\\connect \"app\"\n");
        let alters = database.alter_sql(false, false).unwrap();
        assert!(alters.contains("ALTER DATABASE \"app\" OWNER TO \"alice\";"));
        assert!(alters.contains("GRANT CREATE, TEMPORARY, CONNECT ON DATABASE \"app\""));
        assert!(alters.contains("ALTER DATABASE \"app\" SET search_path = 'public';"));
        assert!(!database.alter_sql(true, true).unwrap().contains("OWNER TO"));
    }

    #[test]
    fn clean_drops_databases_before_roles() {
        let roles = vec![role()];
        let databases = vec![DatabaseGlobals {
            name: "app".to_owned(),
            ..DatabaseGlobals::default()
        }];
        let sql = render_globals(
            &roles,
            &[],
            &[],
            &databases,
            &GlobalsOptions {
                clean: true,
                if_exists: true,
                ..GlobalsOptions::default()
            },
        )
        .unwrap();
        let drop_database = sql.find("DROP DATABASE IF EXISTS").unwrap();
        let drop_role = sql.find("DROP ROLE IF EXISTS").unwrap();
        let create_role = sql.find("CREATE ROLE").unwrap();
        assert!(drop_database < drop_role);
        assert!(drop_role < create_role);
    }

    #[test]
    fn globals_render_roles_memberships_and_tablespaces() {
        let sql = render_globals(
            &[role()],
            &[Membership {
                role: "admins".to_owned(),
                member: "alice".to_owned(),
                admin: false,
            }],
            &[Tablespace {
                name: "fast".to_owned(),
                owner: "alice".to_owned(),
                location: "/mnt/fast".to_owned(),
                options: Vec::new(),
            }],
            &[],
            &GlobalsOptions {
                include_passwords: true,
                ..GlobalsOptions::default()
            },
        )
        .unwrap();
        assert!(sql.contains("CREATE ROLE \"alice\""));
        assert!(sql.contains("GRANT \"admins\" TO \"alice\";"));
        assert!(sql.contains("CREATE TABLESPACE \"fast\""));
    }

    #[test]
    fn database_loop_skips_templates_and_disconnected_databases() {
        let names = database_names([
            ("zeta".to_owned(), true, false),
            ("template0".to_owned(), false, true),
            ("alpha".to_owned(), true, false),
            ("offline".to_owned(), false, false),
        ]);
        assert_eq!(names, ["alpha", "zeta"]);
    }
}
