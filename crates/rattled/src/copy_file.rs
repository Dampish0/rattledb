//! Where the data of a COPY goes: to the client in CopyData frames, or to a file of the
//! server. Owns the framing and buffering, not the data's format.
use super::*;
use protocol::Response;
use std::fs::File;
use std::io::Write;

/// The bytes collected before they are written to the file.
const FULL: usize = 1 << 16;

pub(super) enum Sink<'a> {
    Client(&'a mut TcpStream, &'a mut Vec<u8>),
    File(File, Vec<u8>),
}

fn unwritten(e: io::Error) -> SqlError { engine::server_files::failed("could not write to COPY file", &e) }

impl<'a> Sink<'a> {
    /// The start of the data: the client learns its format, a file is made empty.
    pub(super) fn open(stream: &'a mut TcpStream, out: &'a mut Vec<u8>, spec: &sql::CopyStatement, columns: usize) -> Result<Sink<'a>, SqlError> {
        match &spec.end {
            sql::CopyEnd::File(name) => Ok(Sink::File(engine::server_files::copy_target(name)?, Vec::new())),
            _ => {
                wire::put_copy_response(out, false, columns, spec.binary);
                Ok(Sink::Client(stream, out))
            }
        }
    }

    /// One row, header or trailer.
    pub(super) fn put(&mut self, data: &[u8]) -> Response {
        match self {
            Sink::Client(stream, out) => {
                wire::put_copy_data(out, data);
                flush_large(stream, out)?;
            }
            Sink::File(file, buffer) => {
                buffer.extend_from_slice(data);
                if buffer.len() >= FULL {
                    file.write_all(buffer).map_err(unwritten)?;
                    buffer.clear();
                }
            }
        }
        Ok(())
    }

    /// Several rows, in frames already if they go to the client.
    pub(super) fn put_all(&mut self, data: &[u8]) -> Response {
        match self {
            Sink::Client(stream, out) => {
                out.extend_from_slice(data);
                flush_large(stream, out)?;
                Ok(())
            }
            Sink::File(..) => self.put(data),
        }
    }

    /// The end of the data.
    pub(super) fn close(self) -> Response {
        match self {
            Sink::Client(_, out) => wire::put_empty(out, b'c'),
            Sink::File(mut file, buffer) => file.write_all(&buffer).map_err(unwritten)?,
        }
        Ok(())
    }
}
