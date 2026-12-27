//! `LISTEN`, `UNLISTEN` and `NOTIFY`.
use super::*;

impl<'a> Parser<'a> {
    pub(super) fn listen_statement(&mut self) -> Result<Statement, SqlError> {
        self.skip();
        Ok(Statement::Listen(self.col_id()?.name))
    }

    pub(super) fn unlisten_statement(&mut self) -> Result<Statement, SqlError> {
        self.skip();
        if self.is_op("*") { self.skip(); return Ok(Statement::Unlisten(None)); }
        Ok(Statement::Unlisten(Some(self.col_id()?.name)))
    }

    pub(super) fn notify_statement(&mut self) -> Result<Statement, SqlError> {
        self.skip();
        let channel = self.col_id()?.name;
        let mut payload = String::new();
        if self.eat(&TokenKind::Comma) {
            let TokenKind::String(text) = self.peek().kind.clone() else { return Err(self.unexpected()) };
            self.skip();
            payload = text;
        }
        Ok(Statement::Notify(channel, payload))
    }
}
