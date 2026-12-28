//! Small, non-interactive simple-query client. Share the receiver's TLS
//! policy and require an explicit password challenge before sending a secret.
use std::io::{self, Read, Write};

fn invalid() -> io::Error { io::Error::from(io::ErrorKind::InvalidData) }

fn send(stream: &mut tls::Stream, tag: u8, data: &[u8]) -> io::Result<()> {
    let len = data.len().checked_add(4).and_then(|v| u32::try_from(v).ok()).ok_or_else(invalid)?;
    let mut packet = Vec::new();
    if tag != 0 { packet.push(tag); }
    packet.extend_from_slice(&len.to_be_bytes());
    packet.extend_from_slice(data);
    stream.write_all(&packet)
}

fn row(mut data: &[u8]) -> io::Result<()> {
    let count = u16::from_be_bytes(data.get(..2).ok_or_else(invalid)?.try_into().map_err(|_| invalid())?);
    data = data.get(2..).ok_or_else(invalid)?;
    let mut fields = Vec::new();
    for _ in 0..count {
        let n = wire::read_u32(data).ok_or_else(invalid)?;
        data = data.get(4..).ok_or_else(invalid)?;
        if n == u32::MAX { fields.push("NULL"); continue; }
        fields.push(std::str::from_utf8(data.get(..n as usize).ok_or_else(invalid)?).map_err(|_| invalid())?);
        data = data.get(n as usize..).ok_or_else(invalid)?;
    }
    if !data.is_empty() { return Err(invalid()); }
    writeln!(io::stdout(),"{}",fields.join("\t"))
}

fn query(stream: &mut tls::Stream, user: &str, db: &str, sql: &str) -> io::Result<()> {
    let mut start = wire::PROTOCOL_3_0.to_be_bytes().to_vec();
    start.extend_from_slice(format!("user\0{}\0database\0{}\0\0",user,db).as_bytes());
    send(stream,0,&start)?;
    let mut sent = false;
    let mut login = auth::Client::new("PGPASSWORD",stream.verified(),stream.endpoint.as_deref());
    loop {
        let mut header = [0;5];
        stream.read_exact(&mut header)?;
        let (tag,n) = wire::message_header(header).map_err(|_| invalid())?;
        if n > 16777216 || (tag == b'R' && n > 8192) { return Err(invalid()); }
        let mut data = vec![0;n];
        stream.read_exact(&mut data)?;
        match tag {
            b'R' => {
                let reply = login.request(&data).map_err(|message| {
                    eprintln!("rdb: {}",message);
                    invalid()
                })?;
                if let Some(packet) = reply { stream.write_all(packet.bytes())?; }
            }
            b'Z' if sent => return send(stream,b'X',b""),
            b'Z' if login.authenticated() => { send(stream,b'Q',format!("{}\0",sql).as_bytes())?; sent = true; }
            b'D' if sent => row(&data)?,
            b'N' | b'S' | b'K' | b'T' | b'C' | b'I' => {}
            b'E' => {
                for part in data.split(|b| *b == 0) {
                    if let Some((&b'M',text)) = part.split_first() {
                        eprintln!("{}",std::str::from_utf8(text).unwrap_or("server error"));
                    }
                }
                return Err(invalid());
            }
            _ => return Err(invalid()),
        }
    }
}

const USAGE: &str = "usage: rdb HOST:PORT|DIR:PORT|URL [-h HOST|DIR] [-p PORT] [--sslmode MODE] [--sslrootcert FILE] [--sslpin HEX] [--host NAME] [-U USER] [-d DB] -c SQL";

/// Whom to ask, and what.
#[derive(Default)]
struct Asked {
    host: Option<String>,
    port: Option<String>,
    user: Option<String>,
    db: Option<String>,
    /// For `tls::connect`, each with a space before it.
    options: String,
    sql: Option<String>,
}

/// Undo %XX.
fn plain(text: &str) -> Result<String,String> {
    let bad = || format!("invalid percent-encoded token: \"{}\"",text);
    let mut out = Vec::new();
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%' { out.push(b); continue; }
        let mut digit = || bytes.next().and_then(|d| char::from(d).to_digit(16)).ok_or_else(bad);
        let (high,low) = (digit()?,digit()?);
        match u8::try_from(high.saturating_mul(16).saturating_add(low)) { Ok(b) if b != 0 => out.push(b), _ => return Err(bad()) }
    }
    String::from_utf8(out).map_err(|_| bad())
}

impl Asked {
    /// Take NAME of `--NAME VALUE`, or of a URL's `?NAME=VALUE`.
    fn option(&mut self, name: &str, value: &str) -> Result<(),String> {
        if value.is_empty() || value.contains(char::is_whitespace) { return Err(format!("invalid value for {}",name)); }
        self.options.push_str(&format!(" {}={}",name,value));
        Ok(())
    }

    /// HOST:PORT, DIR:PORT with an absolute path, or a URL as for psql:
    /// postgresql://USER@HOST:PORT/DB?NAME=VALUE&... The directory of a Unix
    /// socket goes into the host with %2F for a slash, or into ?host=.
    fn target(&mut self, text: &str) -> Result<(),String> {
        let Some(url) = text.strip_prefix("postgresql://").or_else(|| text.strip_prefix("postgres://")) else {
            let (host,port) = text.rsplit_once(':').ok_or_else(|| USAGE.to_string())?;
            (self.host,self.port) = (Some(host.to_string()),Some(port.to_string()));
            return Ok(());
        };
        let (url,params) = url.split_once('?').unwrap_or((url,""));
        let (place,db) = url.split_once('/').unwrap_or((url,""));
        let (user,place) = place.rsplit_once('@').unwrap_or(("",place));
        if user.contains(':') { return Err("give the password in PGPASSWORD, not in the URL".to_string()); }
        let (host,port) = match place.rsplit_once(':') { Some((host,port)) if !port.contains(']') => (host,port), _ => (place,"") };
        let given = |text: &str| plain(text).map(|text| Some(text).filter(|text| !text.is_empty()));
        (self.user,self.db,self.host,self.port) = (given(user)?,given(db)?,given(host)?,given(port)?);
        for param in params.split('&').filter(|p| !p.is_empty()) {
            let (name,value) = param.split_once('=').ok_or_else(|| format!("missing key/value separator \"=\" in URI query parameter: \"{}\"",param))?;
            let value = plain(value)?;
            match name {
                "host" => self.host = Some(value),
                "port" => self.port = Some(value),
                "user" => self.user = Some(value),
                "dbname" => self.db = Some(value),
                "sslmode" | "sslrootcert" => self.option(name,&value)?,
                _ => return Err(format!("invalid URI query parameter: \"{}\"",name)),
            }
        }
        Ok(())
    }

    fn parse(args: &[String]) -> Result<Asked,String> {
        let mut asked = Asked::default();
        let mut args = args.iter();
        let mut first = true;
        while let Some(arg) = args.next() {
            if std::mem::take(&mut first) && !arg.starts_with('-') { asked.target(arg)?; continue; }
            let v = args.next().ok_or_else(|| USAGE.to_string())?;
            match arg.as_str() {
                "-h" => asked.host = Some(v.clone()),
                "-p" => asked.port = Some(v.clone()),
                "-U" => asked.user = Some(v.clone()),
                "-d" => asked.db = Some(v.clone()),
                "-c" => asked.sql = Some(v.clone()),
                "--sslmode" | "--sslrootcert" | "--sslpin" | "--host" => asked.option(arg.get(2..).unwrap_or(""),v)?,
                _ => return Err(USAGE.to_string()),
            }
        }
        Ok(asked)
    }

    /// What `tls::connect` takes.
    fn address(&self) -> Result<String,String> {
        let host = self.host.as_deref().filter(|host| !host.is_empty()).ok_or_else(|| "missing host".to_string())?;
        let port = self.port.as_deref().unwrap_or("5432");
        if port.parse::<u16>().is_err() { return Err(format!("invalid port number: \"{}\"",port)); }
        if host.contains(char::is_whitespace) { return Err("invalid host".to_string()); }
        // An IPv6 address needs its brackets before a port.
        Ok(if host.contains(':') && !host.starts_with(['[','/']) { format!("[{}]:{}{}",host,port,self.options) }
            else { format!("{}:{}{}",host,port,self.options) })
    }
}

fn run() -> Result<(),String> {
    let asked = Asked::parse(&std::env::args().skip(1).collect::<Vec<_>>())?;
    let text = asked.sql.as_deref().ok_or_else(|| USAGE.to_string())?;
    let mut stream = tls::connect(&asked.address()?)?;
    let name = |given: &Option<String>| given.clone().unwrap_or_else(|| "rattledb".to_string());
    let result = query(&mut stream,&name(&asked.user),&name(&asked.db),text);
    stream.close_notify();
    result.map_err(|e| e.to_string())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("rdb: {}",e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(args: &[&str]) -> Result<String,String> {
        Asked::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())?.address()
    }

    #[test]
    fn finds_the_server_by_every_form() {
        for (args,to) in [
            (["127.0.0.1:5433"].as_slice(),"127.0.0.1:5433"), (&["[::1]:5433"],"[::1]:5433"), (&["/run/db:5433"],"/run/db:5433"),
            (&["-h","/run/db"],"/run/db:5432"), (&["-h","::1","-p","7"],"[::1]:7"),
            (&["postgresql://%2Frun%2Fdb:5433/shop"],"/run/db:5433"), (&["postgres:///shop?host=/run/db&port=5433"],"/run/db:5433"),
            (&["postgresql://bob@db.example/shop?sslmode=require"],"db.example:5432 sslmode=require"),
            (&["postgresql://[::1]:7"],"[::1]:7"), (&["postgresql://[::1]"],"[::1]:5432"),
            (&["h:1","--sslmode","disable"],"h:1 sslmode=disable"),
        ] { assert!(address(args).as_deref() == Ok(to)); }
        for bad in [["nowhere"].as_slice(),&["postgresql://"],&["postgresql://h:x"],&["postgresql://a:b@h"],&["postgresql://h%2"],
            &["postgresql://h?x=1"],&["postgresql://h?x"],&["-h","a b"],&["-p","1"],&["h:1","-h"],&["h:1","--sslmode","a b"]] { assert!(address(bad).is_err()); }
    }

    #[test]
    fn takes_user_and_database_from_a_url() {
        let args = ["postgresql://b%6Fb@/shop?host=/d&dbname=other","-c","select 1"].map(str::to_string);
        let asked = Asked::parse(&args).unwrap_or_default();
        assert!(asked.user.as_deref() == Some("bob") && asked.db.as_deref() == Some("other") && asked.sql.as_deref() == Some("select 1"));
    }
}
