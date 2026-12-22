//! Interactive prompt construction.
//!
//! The prompt mirrors psql: `dbname=# ` for a superuser and `dbname=> `
//! otherwise, with `-` replacing `=` while a statement continues on the next
//! line (`dbname-# ` or `dbname-> `).

/// The first-line prompt.
#[must_use]
pub fn primary_prompt(database: &str, superuser: bool) -> String {
    format!("{database}={} ", if superuser { '#' } else { '>' })
}

/// The continuation prompt used while a statement is incomplete.
#[must_use]
pub fn continuation_prompt(database: &str, superuser: bool) -> String {
    format!("{database}-{} ", if superuser { '#' } else { '>' })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_prompt_reflects_role() {
        assert_eq!(primary_prompt("postgres", true), "postgres=# ");
        assert_eq!(primary_prompt("app", false), "app=> ");
    }

    #[test]
    fn continuation_prompt_reflects_role() {
        assert_eq!(continuation_prompt("postgres", true), "postgres-# ");
        assert_eq!(continuation_prompt("app", false), "app-> ");
    }
}
