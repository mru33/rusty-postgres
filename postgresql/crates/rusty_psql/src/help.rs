//! Help text for `\h` and `\?`.
//!
//! [`SQL_HELP`] is the checked-in table of supported SQL statement help, and
//! [`META_HELP`] is the grouped meta-command help printed by `\?`.

/// Grouped meta-command help shown by `\?`.
pub const META_HELP: &str = r"General
  \q                     quit psql
  \?                     show this help
  \conninfo              display information about the current connection
  \echo [STRING]         write string to standard output
  \qecho [STRING]        write string to query output stream
  \i FILE                execute commands from file
  \ir FILE               execute commands from file, relative to current script
  \o [FILE]              send query output to FILE, or back to stdout with - or no argument
  \g [FILE|CMD]          execute the query buffer, optionally writing to a file or pipe
  \gx [FILE|CMD]         execute the query buffer with expanded output
  \gexec                 execute every result cell as SQL
  \gdesc                 describe the query's result columns without executing it
  \gset [PREFIX]         execute the query and store the single result row in variables
  \watch [SEC] [COUNT]   execute the query repeatedly
  \copy ...             perform client-side COPY to or from a file or stdin/stdout
  \e [FILE] [LINE]       edit the query buffer or a file and execute it
  \password [USER]      change a role's password
  \h [NAME]              SQL help

Variables and conditions
  \set [NAME [VALUE]]    set or unset a variable; list variables without arguments
  \unset NAME            unset a variable
  \reset [NAME]          reset one variable or all of them
  \if EXPR               begin a conditional block
  \elif EXPR             alternative branch
  \else                  fallback branch
  \endif                 end a conditional block

Connection
  \c [DBNAME]            connect to a database
  \encoding [ENCODING]   show or set client encoding

Informational
  \d [NAME]              describe table, view, sequence or index
  \dt [PATTERN]          list tables
  \di [PATTERN]          list indexes
  \ds [PATTERN]          list sequences
  \dv [PATTERN]          list views
  \dm [PATTERN]          list materialized views
  \dn [PATTERN]          list schemas
  \du [PATTERN]          list roles
  \df [PATTERN]          list functions
  \dx [PATTERN]          list extensions
  \dp [PATTERN]          list access privileges
  \z [PATTERN]           alias for \dp
  \dd [PATTERN]          list object descriptions
  \dT [PATTERN]          list data types
  \dD [PATTERN]          list domains
  \l                     list databases
  \ef [NAME]             edit a function definition
  \ev [NAME]             edit a view definition
  \sf [NAME]             show a function definition
  \sv [NAME]             show a view definition
  \lo_list               list large objects
  \lo_import FILE        import a large object
  \lo_export OID FILE    export a large object
  \lo_unlink OID         remove a large object

Formatting
  \pset [NAME [VALUE]]   set table output option
  \x                     toggle expanded output
  \timing                toggle timing of commands
";

/// Help for one SQL statement keyword.
pub const SQL_HELP: &[(&str, &str)] = &[
    (
        "ANALYZE",
        "Command:     ANALYZE\n\
         Description: collect statistics about a database\n\
         Syntax:\n\
         ANALYZE [ ( option [, ...] ) ] [ table_and_columns [, ...] ]\n",
    ),
    (
        "BEGIN",
        "Command:     BEGIN\n\
         Description: start a transaction block\n\
         Syntax:\n\
         BEGIN [ WORK | TRANSACTION ] [ transaction_mode [, ...] ]\n",
    ),
    (
        "COMMIT",
        "Command:     COMMIT\n\
         Description: commit the current transaction\n\
         Syntax:\n\
         COMMIT [ WORK | TRANSACTION ]\n",
    ),
    (
        "COPY",
        "Command:     COPY\n\
         Description: copy data between a file and a table\n\
         Syntax:\n\
         COPY table_name [ ( column_name [, ...] ) ]\n\
             FROM STDIN [ [ WITH ] ( option [, ...] ) ]\n\
         COPY table_name [ ( column_name [, ...] ) ]\n\
             TO STDOUT [ [ WITH ] ( option [, ...] ) ]\n",
    ),
    (
        "CREATE INDEX",
        "Command:     CREATE INDEX\n\
         Description: define a new index\n\
         Syntax:\n\
         CREATE [ UNIQUE ] INDEX name ON table_name ( column_name [, ...] )\n",
    ),
    (
        "CREATE TABLE",
        "Command:     CREATE TABLE\n\
         Description: define a new table\n\
         Syntax:\n\
         CREATE TABLE table_name ( column_name data_type [ column_constraint ... ] [, ...] )\n",
    ),
    (
        "CREATE VIEW",
        "Command:     CREATE VIEW\n\
         Description: define a new view\n\
         Syntax:\n\
         CREATE VIEW view_name AS query\n",
    ),
    (
        "DELETE",
        "Command:     DELETE\n\
         Description: delete rows of a table\n\
         Syntax:\n\
         DELETE FROM table_name [ WHERE condition ]\n",
    ),
    (
        "DROP TABLE",
        "Command:     DROP TABLE\n\
         Description: remove a table\n\
         Syntax:\n\
         DROP TABLE [ IF EXISTS ] table_name [, ...]\n",
    ),
    (
        "EXPLAIN",
        "Command:     EXPLAIN\n\
         Description: show the execution plan of a statement\n\
         Syntax:\n\
         EXPLAIN [ ANALYZE ] statement\n",
    ),
    (
        "INSERT",
        "Command:     INSERT\n\
         Description: create new rows in a table\n\
         Syntax:\n\
         INSERT INTO table_name [ ( column_name [, ...] ) ]\n\
             VALUES ( expression [, ...] ) [, ...]\n",
    ),
    (
        "ROLLBACK",
        "Command:     ROLLBACK\n\
         Description: abort the current transaction\n\
         Syntax:\n\
         ROLLBACK [ WORK | TRANSACTION ]\n",
    ),
    (
        "SELECT",
        "Command:     SELECT\n\
         Description: retrieve rows from a table or view\n\
         Syntax:\n\
         SELECT [ ALL | DISTINCT ] expression [ AS output_name ] [, ...]\n\
             [ FROM from_item [, ...] ]\n\
             [ WHERE condition ]\n\
             [ GROUP BY expression [, ...] ]\n\
             [ HAVING condition ]\n\
             [ ORDER BY expression [ ASC | DESC ] [, ...] ]\n\
             [ LIMIT count ] [ OFFSET start ]\n",
    ),
    (
        "SET",
        "Command:     SET\n\
         Description: change a run-time parameter\n\
         Syntax:\n\
         SET [ SESSION | LOCAL ] configuration_parameter { TO | = } value\n\
         SET [ SESSION | LOCAL ] TIME ZONE value\n",
    ),
    (
        "SHOW",
        "Command:     SHOW\n\
         Description: show the value of a run-time parameter\n\
         Syntax:\n\
         SHOW configuration_parameter\n\
         SHOW ALL\n",
    ),
    (
        "UPDATE",
        "Command:     UPDATE\n\
         Description: update rows of a table\n\
         Syntax:\n\
         UPDATE table_name SET column_name = expression [, ...]\n\
             [ WHERE condition ]\n",
    ),
    (
        "VACUUM",
        "Command:     VACUUM\n\
         Description: garbage-collect and optionally analyze a database\n\
         Syntax:\n\
         VACUUM [ ( option [, ...] ) ] [ table_name ]\n",
    ),
];

/// Help for psql's special variables, shown by `--help=variables`.
pub const VARIABLES_HELP: &str = "\
Variables set after each query:
  SQLSTATE              SQLSTATE code of the last query (00000 on success)
  ERROR                 true after a failed query, false after a success
  ROW_COUNT             rows affected by the last query
  LAST_ERROR_MESSAGE    primary message of the last error

Variables that change behaviour:
  ON_ERROR_STOP         stop a script on the first error (on/off)
  HISTSIZE              maximum number of history entries
  PSQL_HISTORY          history file path
  PSQL_PAGER, PAGER     pager command
  PSQL_EDITOR, EDITOR   editor used by \\e, \\ef and \\ev
";

/// The meta-command help text.
#[must_use]
pub fn meta_help() -> &'static str {
    META_HELP
}

/// Looks up SQL help, case-insensitively and ignoring extra whitespace.
#[must_use]
pub fn sql_help(topic: &str) -> Option<&'static str> {
    let wanted = normalize(topic);
    SQL_HELP
        .iter()
        .find(|(name, _)| normalize(name) == wanted)
        .map(|(_, text)| *text)
}

/// Available SQL help topics, in table order.
#[must_use]
pub fn topics() -> Vec<&'static str> {
    SQL_HELP.iter().map(|(name, _)| *name).collect()
}

fn normalize(topic: &str) -> String {
    topic
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_help_is_case_insensitive() {
        assert!(sql_help("select").unwrap().contains("Command:     SELECT"));
        assert!(
            sql_help("  Create   Table ")
                .unwrap()
                .contains("CREATE TABLE")
        );
        assert!(
            sql_help("create table")
                .unwrap()
                .contains("define a new table")
        );
    }

    #[test]
    fn unknown_sql_help_is_none() {
        assert_eq!(sql_help("FROBNICATE"), None);
    }

    #[test]
    fn topics_include_supported_statements() {
        let topics = topics();
        assert!(topics.contains(&"SELECT"));
        assert!(topics.contains(&"COPY"));
        assert!(topics.contains(&"BEGIN"));
    }

    #[test]
    fn meta_help_is_grouped() {
        let help = meta_help();
        assert!(help.contains("General"));
        assert!(help.contains("Connection"));
        assert!(help.contains("Informational"));
        assert!(help.contains("Formatting"));
        assert!(help.contains("\\if EXPR"));
        assert!(help.contains("\\copy"));
    }
}
