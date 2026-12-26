//! The functions that show the files of the server: `pg_read_file`, `pg_ls_dir`,
//! `pg_stat_file` and their relatives. Owns what they give and who may call them;
//! how a file is found and which error a failure is belongs to `server_files`.
//!
//! Only superusers may call them, and members of `pg_monitor` those that list one
//! fixed folder. PostgreSQL's checks of the path itself, for roles that were granted
//! EXECUTE, have no use here: rights on built-in functions can't be changed.
use super::*;
use crate::server_files::{failed, place};
use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use types::Value;

type Res<T> = Result<T,SqlError>;

/// How much of a file is read between two looks at a cancel request.
const PIECE: u64 = 1 << 18;
/// PostgreSQL's longest value, less its header.
const LONGEST: i64 = (1 << 30) - 5;

/// The functions here that give one value.
pub(super) fn is_function(name: &str) -> bool {
    matches!(name,"pg_read_file" | "pg_read_binary_file" | "pg_current_logfile" | "pg_rotate_logfile")
}

/// Whether a call reaches outside the tables, so that it runs once for each row.
pub(super) fn outside(name: &str) -> bool { is_function(name) || lo_functions::is_function(name) || utility::volatile(name) }

/// The parameters and result of a call with `n` arguments.
pub(super) fn signature(name: &str, n: usize) -> Option<(Vec<Type>, Type)> {
    use Type::{Bool, Bytea, Int8, Text};
    let result = if name == "pg_read_binary_file" { Bytea } else { Text };
    Some(match (name,n) {
        ("pg_read_file" | "pg_read_binary_file",1) => (vec![Text],result),
        ("pg_read_file" | "pg_read_binary_file",2) => (vec![Text,Bool],result),
        ("pg_read_file" | "pg_read_binary_file",3) => (vec![Text,Int8,Int8],result),
        ("pg_read_file" | "pg_read_binary_file",4) => (vec![Text,Int8,Int8,Bool],result),
        ("pg_current_logfile",0 | 1) => (vec![Text;n],Text),
        ("pg_rotate_logfile",0) => (vec![],Bool),
        _ => return None,
    })
}

/// The functions here that a FROM item can call, but for `pg_ls_dir` with several columns.
pub(super) fn is_listing(name: &str) -> bool {
    matches!(name,"pg_ls_dir" | "pg_stat_file") || is_folder(name)
}

/// The functions that list one fixed folder.
pub(super) fn is_folder(name: &str) -> bool {
    matches!(name,"pg_ls_logdir" | "pg_ls_waldir" | "pg_ls_tmpdir" | "pg_ls_archive_statusdir" | "pg_ls_logicalsnapdir"
        | "pg_ls_logicalmapdir" | "pg_ls_replslotdir")
}

/// The parameters and columns of a listing with `n` arguments. `alias` names a single column.
pub(super) fn listing<'a>(name: &str, n: usize, alias: &'a str) -> Option<(Vec<Type>, Vec<(&'a str,Type)>)> {
    use Type::{Bool, Int8, Text, Timestamptz};
    let params = match (name,n) {
        ("pg_ls_dir",1) => vec![Text],
        ("pg_ls_dir",3) => vec![Text,Bool,Bool],
        ("pg_stat_file",1) => vec![Text],
        ("pg_stat_file",2) => vec![Text,Bool],
        ("pg_ls_tmpdir",1) => vec![Int8],
        ("pg_ls_replslotdir",1) => vec![Text],
        ("pg_ls_replslotdir",_) => return None,
        (_,0) if is_folder(name) => vec![],
        _ => return None,
    };
    let columns = match name {
        "pg_ls_dir" => vec![(alias,Text)],
        "pg_stat_file" => vec![("size",Int8),("access",Timestamptz),("modification",Timestamptz),("change",Timestamptz),
            ("creation",Timestamptz),("isdir",Bool)],
        _ => vec![("name",Text),("size",Int8),("modification",Timestamptz)],
    };
    Some((params,columns))
}

/// A time of a file, in whole seconds as PostgreSQL shows it.
fn moment(seconds: i64) -> Res<Value> {
    Ok(Value::Temporal(types::from_unix_micros(seconds.saturating_mul(1_000_000))?))
}

fn length(about: &Metadata) -> Value { Value::Int8(i64::try_from(about.len()).unwrap_or(i64::MAX)) }

fn yes(a: &[Value], i: usize) -> bool { a.get(i) == Some(&Value::Bool(true)) }

fn name(a: &[Value]) -> Res<&str> {
    match a.first() { Some(Value::Text(s)) => Ok(s.as_str()), _ => Err(SqlError::new("XX000","a file name was expected".to_string())) }
}

/// The value unless the file or folder is missing and that is all right.
fn unless_missing<T>(found: std::io::Result<T>, missing_ok: bool, message: impl FnOnce() -> String) -> Res<Option<T>> {
    match found {
        Ok(v) => Ok(Some(v)),
        Err(e) if missing_ok && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(&message(),&e)),
    }
}

impl Engine {
    fn directory(&self) -> &str { self.settings.value("data_directory").unwrap_or(".") }

    fn may_call(&self, name: &str) -> Res<()> {
        let monitors = is_folder(name) || name == "pg_current_logfile";
        if self.superuser() || monitors && self.sec().has(self.uid(),3373,"usage") { return Ok(()); }
        Err(roles::denied(format!("permission denied for function {}",name)))
    }

    pub(super) fn file_function(&self, called: &str, a: &[Value]) -> Res<Value> {
        self.may_call(called)?;
        match called {
            // The server writes its log to its standard error and keeps no file of it.
            "pg_current_logfile" => match a.first() {
                Some(Value::Text(s)) if !matches!(s.as_str(),"stderr" | "csvlog" | "jsonlog") =>
                    Err(SqlError::new("22023",format!("log format \"{}\" is not supported",s))
                        .with_hint("The supported log formats are \"stderr\", \"csvlog\", and \"jsonlog\".".to_string())),
                _ => Ok(Value::Null),
            },
            "pg_rotate_logfile" => {
                self.warn(SqlError::new("01000","rotation not possible because log collection not active".to_string()));
                Ok(Value::Bool(false))
            }
            _ => {
                let part = match (a.get(1),a.get(2)) {
                    (Some(Value::Int8(from)),Some(Value::Int8(n))) => Some((*from,*n)),
                    _ => None,
                };
                let Some(data) = self.file_part(name(a)?,part,yes(a,if part.is_some() { 3 } else { 1 }))? else { return Ok(Value::Null); };
                if called == "pg_read_binary_file" { return Ok(Value::Bytea(data)); }
                types::utf8(&data)?;
                String::from_utf8(data).map(Value::Text).map_err(|e| types::invalid_utf8(e.as_bytes()))
            }
        }
    }

    /// The bytes of a file, or some of them: a negative start counts from the end.
    fn file_part(&self, name: &str, part: Option<(i64,i64)>, missing_ok: bool) -> Res<Option<Vec<u8>>> {
        let (from,most) = part.unwrap_or((0,LONGEST));
        if most < 0 { return Err(SqlError::new("22023","requested length cannot be negative".to_string())); }
        if most > LONGEST { return Err(SqlError::new("22023","requested length too large".to_string())); }
        let found = File::open(place(self.directory(),name));
        let Some(mut file) = unless_missing(found,missing_ok,|| format!("could not open file \"{}\" for reading",name))? else { return Ok(None); };
        if from != 0 {
            let start = if from < 0 { SeekFrom::End(from) } else { SeekFrom::Start(from.unsigned_abs()) };
            file.seek(start).map_err(|e| failed(&format!("could not seek in file \"{}\"",name),&e))?;
        }
        // One byte more tells a file that is too long from one that just fits.
        let mut left = if part.is_some() { most.unsigned_abs() } else { most.unsigned_abs().saturating_add(1) };
        let mut data = Vec::new();
        // The caller counts the value that it keeps.
        let mark = self.memory.mark();
        while left > 0 {
            self.check_cancel()?;
            let n = (&mut file).take(left.min(PIECE)).read_to_end(&mut data)
                .map_err(|e| failed(&format!("could not read file \"{}\"",name),&e))?;
            if n == 0 { break; }
            self.memory.add(n)?;
            left = left.saturating_sub(n as u64);
        }
        self.memory.release(mark);
        if part.is_none() && left == 0 { return Err(SqlError::new("54000","file length too large".to_string())); }
        Ok(Some(data))
    }

    /// The rows of a listing.
    pub(super) fn file_rows(&self, called: &str, a: &[Value]) -> Res<Vec<Row>> {
        self.may_call(called)?;
        match called {
            "pg_ls_dir" => {
                let (from,mut out) = (name(a)?,Vec::new());
                if yes(a,2) { out.extend([".",".."].map(|s| vec![Value::Text(s.to_string())])); }
                let there = self.folder(from,yes(a,1),|file,_| { out.push(vec![Value::Text(file)]); Ok(()) })?;
                Ok(if there { out } else { Vec::new() })
            }
            "pg_stat_file" => {
                let file = name(a)?;
                let found = std::fs::metadata(place(self.directory(),file));
                Ok(vec![match unless_missing(found,yes(a,1),|| format!("could not stat file \"{}\"",file))? {
                    Some(about) => vec![length(&about),moment(about.atime())?,moment(about.mtime())?,moment(about.ctime())?,
                        Value::Null,Value::Bool(about.is_dir())],
                    None => vec![Value::Null;6],
                }])
            }
            "pg_ls_logdir" => self.files("log"),
            "pg_ls_waldir" => self.files("wal"),
            // Files for sorts and spools have no name while they are used, and the folders of
            // PostgreSQL's archiver and logical decoding don't exist here.
            "pg_ls_tmpdir" => match a.first() {
                Some(Value::Int8(id)) if !matches!(id,1663 | 1664) =>
                    Err(SqlError::new("42704",format!("tablespace with OID {} does not exist",id))),
                _ => Ok(Vec::new()),
            },
            "pg_ls_replslotdir" => {
                let slot = name(a)?;
                let slots = match &self.replication { Some(node) => node.slots()?, None => Vec::new() };
                if slots.iter().any(|s| s.name == slot) { return Ok(Vec::new()); }
                Err(SqlError::new("42704",format!("replication slot \"{}\" does not exist",slot)))
            }
            _ => Ok(Vec::new()),
        }
    }

    /// The files of a folder with their size and time, without hidden ones and other folders.
    fn files(&self, folder: &str) -> Res<Vec<Row>> {
        let mut out = Vec::new();
        self.folder(folder,false,|file,path| {
            if file.starts_with('.') { return Ok(()); }
            // One that is gone by now isn't listed.
            let found = std::fs::metadata(path);
            let Some(about) = unless_missing(found,true,|| format!("could not stat file \"{}/{}\"",folder,file))? else { return Ok(()); };
            if about.is_file() { out.push(vec![Value::Text(file),length(&about),moment(about.mtime())?]); }
            Ok(())
        })?;
        Ok(out)
    }

    /// Gives `each` the name and path of what a folder holds. False if it is missing and that
    /// is all right.
    fn folder(&self, name: &str, missing_ok: bool, mut each: impl FnMut(String,&str) -> Res<()>) -> Res<bool> {
        let path = place(self.directory(),name);
        let Some(entries) = unless_missing(std::fs::read_dir(&path),missing_ok,|| format!("could not open directory \"{}\"",name))? else { return Ok(false); };
        for entry in entries {
            self.check_cancel()?;
            let entry = entry.map_err(|e| failed(&format!("could not read directory \"{}\"",name),&e))?;
            let raw = entry.file_name();
            let file = raw.to_str().ok_or_else(|| types::invalid_utf8(raw.as_encoded_bytes()))?.to_string();
            let whole = format!("{}/{}",path,file);
            each(file,&whole)?;
        }
        Ok(true)
    }
}
