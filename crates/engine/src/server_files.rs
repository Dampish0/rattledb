//! Files of the server's machine that `COPY`, `lo_import` and `lo_export` read and write.
//! Owns how they are opened and what is reported when that fails, with PostgreSQL's
//! messages and SQLSTATEs. The callers check who may use them.
use super::*;
use std::fs::File;
use std::io;

/// What the operating system said, and the SQLSTATE that PostgreSQL gives it.
fn reason(e: &io::Error) -> (String, &'static str) {
    let text = e.to_string();
    let Some((message, rest)) = text.rsplit_once(" (os error ") else { return (text, "58030") };
    let code = match rest.trim_end_matches(')').parse::<i32>().unwrap_or(0) {
        1 | 13 | 30 => "42501",
        2 => "58P01",
        17 => "58P02",
        20 | 21 | 39 => "42809",
        28 | 122 => "53100",
        12 => "53200",
        23 | 24 => "53000",
        5 => "58030",
        _ => "XX000",
    };
    (message.to_string(), code)
}

/// `message`, then what the operating system said.
pub fn failed(message: &str, e: &io::Error) -> SqlError {
    let (text, code) = reason(e);
    SqlError::new(code, format!("{}: {}", message, text))
}

/// A name as the server finds it: PostgreSQL works in its data directory.
pub(super) fn place(directory: &str, name: &str) -> String {
    if name.is_empty() || name.starts_with('/') { return name.to_string(); }
    format!("{}/{}", directory, name)
}

/// The two failures where psql's `\copy` may be what the user wanted.
fn hinted(error: SqlError, hint: &str) -> SqlError {
    if matches!(error.code, "58P01" | "42501") { error.with_hint(hint.to_string()) } else { error }
}

/// The file that `COPY ... FROM` reads.
pub fn copy_source(directory: &str, name: &str) -> Result<File, SqlError> {
    let file = File::open(place(directory, name)).map_err(|e| hinted(
        failed(&format!("could not open file \"{}\" for reading", name), &e),
        "COPY FROM instructs the PostgreSQL server process to read a file. You may want a client-side facility such as psql's \\copy."))?;
    let about = file.metadata().map_err(|e| failed(&format!("could not stat file \"{}\"", name), &e))?;
    if about.is_dir() { return Err(SqlError::new("42809", format!("\"{}\" is a directory", name))); }
    Ok(file)
}

/// The file that `COPY ... TO` writes, now empty. Its name must be absolute, so that nobody
/// overwrites a file of the database by mistake.
pub fn copy_target(name: &str) -> Result<File, SqlError> {
    if !name.starts_with('/') {
        return Err(SqlError::new("42602", "relative path not allowed for COPY to file".to_string()));
    }
    File::create(name).map_err(|e| hinted(
        failed(&format!("could not open file \"{}\" for writing", name), &e),
        "COPY TO instructs the PostgreSQL server process to write a file. You may want a client-side facility such as psql's \\copy."))
}

/// The file that `lo_import` reads.
pub(super) fn object_source(directory: &str, name: &str) -> Result<File, SqlError> {
    File::open(place(directory, name)).map_err(|e| failed(&format!("could not open server file \"{}\"", name), &e))
}

/// The file that `lo_export` writes, now empty.
pub(super) fn object_target(directory: &str, name: &str) -> Result<File, SqlError> {
    File::create(place(directory, name)).map_err(|e| failed(&format!("could not create server file \"{}\"", name), &e))
}

impl Engine {
    /// Whether the current role may use COPY with a file or a program of the server.
    pub fn copy_allowed(&self, spec: &sql::CopyStatement) -> Result<(), SqlError> {
        let (role, name, what, may) = match (&spec.end, spec.input) {
            (sql::CopyEnd::Client, _) => return Ok(()),
            (sql::CopyEnd::Program(_), _) => (4571, "pg_execute_server_program", "to or from an external program", "to or from an external program"),
            (sql::CopyEnd::File(_), true) => (4569, "pg_read_server_files", "from a file", "from a file"),
            (sql::CopyEnd::File(_), false) => (4570, "pg_write_server_files", "to a file", "to a file"),
        };
        if self.sec().has(self.uid(), role, "usage") { return Ok(()); }
        Err(roles::denied(format!("permission denied to COPY {}", what))
            .with_detail(format!("Only roles with privileges of the \"{}\" role may COPY {}.", name, may))
            .with_hint("Anyone can COPY to stdout or from stdin. psql's \\copy command also works for anyone.".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_relative_to_the_data_directory() {
        assert!(place("/data", "a/b") == "/data/a/b");
        assert!(place("/data", "/a") == "/a");
        assert!(place("/data", "").is_empty());
    }

    #[test]
    fn a_missing_file_has_its_code_and_hint() {
        let e = copy_source("/", "/rattledb/none").err();
        assert!(e.as_ref().is_some_and(|e| e.code == "58P01" && e.hint.is_some()));
        assert!(e.is_some_and(|e| e.message == "could not open file \"/rattledb/none\" for reading: No such file or directory"));
        assert!(copy_source("/", "/").err().is_some_and(|e| e.code == "42809" && e.message == "\"/\" is a directory"));
        assert!(copy_target("x").err().is_some_and(|e| e.code == "42602"));
    }
}
