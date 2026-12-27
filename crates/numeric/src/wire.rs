use super::*;

fn short() -> SqlError {
    error("08P01", "insufficient data left in message")
}

fn word(bytes: &[u8], offset: usize) -> Result<u16, SqlError> {
    let a = *bytes.get(offset).ok_or_else(short)?;
    let b = *bytes.get(offset + 1).ok_or_else(short)?;
    Ok(u16::from_be_bytes([a, b]))
}

fn invalid(field: &str) -> SqlError {
    SqlError::new("22P03", format!("invalid {} in external \"numeric\" value", field))
}

impl Numeric {
    /// PostgreSQL numeric_send payload, without the message's length prefix.
    pub fn send(&self) -> Vec<u8> {
        let sign: u16 = match self.kind() {
            Nan => 0xc000,
            PlusInf => 0xd000,
            MinusInf => 0xf000,
            Negative => 0x4000,
            _ => 0,
        };
        // PostgreSQL transmits bit 5 of dscale for either infinity.
        let scale = if matches!(self.kind(), PlusInf | MinusInf) { 32 } else { self.dscale as u16 };
        let mut bytes = Vec::with_capacity(self.digits().len().saturating_add(4).saturating_mul(2));
        bytes.extend_from_slice(&(self.digits().len() as u16).to_be_bytes());
        bytes.extend_from_slice(&(self.weight as i16).to_be_bytes());
        bytes.extend_from_slice(&sign.to_be_bytes());
        bytes.extend_from_slice(&scale.to_be_bytes());
        for d in self.digits().iter() {
            bytes.extend_from_slice(&d.to_be_bytes());
        }
        bytes
    }

    /// Consume exactly one payload. Like numeric_recv, validate every group
    /// (even on specials) and discard fractional digits beyond dscale.
    pub fn recv(bytes: &[u8]) -> Result<Self, SqlError> {
        let n = word(bytes, 0)? as usize;
        let weight = word(bytes, 2)? as i16 as i32;
        let kind = match word(bytes, 4)? {
            0 => Positive,
            0x4000 => Negative,
            0xc000 => Nan,
            0xd000 => PlusInf,
            0xf000 => MinusInf,
            _ => return Err(invalid("sign")),
        };
        let scale = word(bytes, 6)? as i32;
        if scale > MAX_SCALE {
            return Err(invalid("scale"));
        }
        // Nearly every number fits into the first of the two.
        let mut few = [0u16; FEW];
        let mut many = Vec::with_capacity(if n > FEW { n.min(bytes.len() / 2) } else { 0 });
        let mut groups = bytes.get(8..).unwrap_or_default().chunks(2);
        for i in 0..n {
            let d = match groups.next() {
                Some(&[a, b]) => u16::from_be_bytes([a, b]),
                _ => return Err(short()),
            };
            if d >= 10000 {
                return Err(invalid("digit"));
            }
            match few.get_mut(i) {
                Some(place) if n <= FEW => *place = d,
                _ => many.push(d),
            }
        }
        if bytes.len() != 8 + 2 * n {
            return Err(error("22P03", "incorrect binary data format"));
        }
        if !matches!(kind, Positive | Negative) {
            return Ok(Self::empty(kind));
        }
        let value = Self::finite(kind == Negative, weight, scale, if n > FEW { &many } else { &few });
        // Usually there is nothing beyond dscale.
        if (value.weight + 1) * 4 + scale >= value.digits().len() as i32 * 4 { return value.checked(); }
        value.quantize(scale, false).checked()
    }

    /// A number that is ordered like the values, though different values may
    /// share one: the first bytes of `key`.
    pub fn start(&self) -> u64 {
        let class = (self.kind() as u64) << 56;
        if !matches!(self.kind(), Negative | Positive) { return class; }
        let digit = |i: usize| self.digits().get(i).map_or(0, |d| u64::from(*d) + 1);
        let rest = (((self.weight + 32768) as u16 as u64) << 40) | (digit(0) << 24) | (digit(1) << 8) | (digit(2) >> 8);
        class | if self.negative() { rest ^ 0x00ff_ffff_ffff_ffff } else { rest }
    }

    /// Prefix-free ascending B+tree key. Compare as unsigned bytes. For a
    /// descending column complement the whole key, including its type byte.
    pub fn key(&self) -> Vec<u8> {
        let mut bytes = vec![self.kind() as u8];
        if matches!(self.kind(), Negative | Positive) {
            let mask = if self.negative() { u16::MAX } else { 0 };
            bytes.extend_from_slice(&(((self.weight + 32768) as u16) ^ mask).to_be_bytes());
            for d in self.digits().iter() {
                bytes.extend_from_slice(&((*d + 1) ^ mask).to_be_bytes());
            }
            bytes.extend_from_slice(&mask.to_be_bytes());
        }
        bytes
    }
}
