//! Long values that go from a stored row into a new one as they are. A copy of
//! a table needn't unpack them only to pack them again, nor try once more those
//! that didn't get shorter.
use crate::bytes::Bytes;
use crate::codec::{self, Span};
use crate::{Getter, SqlError, Tid, Txn};
use std::sync::Arc;
use types::Value;

/// The long values of a stored row that a new row gets.
pub struct Kept {
    from: Bytes,
    spans: Vec<Span>,
}

impl Kept {
    /// How many bytes they take.
    pub fn size(&self) -> usize { self.spans.iter().fold(0usize,|n,s| n.saturating_add(s.to.saturating_sub(s.from))) }

    /// The bytes for this column of the new row, if it gets one of them.
    pub(crate) fn at(&self, column: usize) -> Option<&[u8]> {
        let span = self.spans.iter().find(|s| s.column == column)?;
        self.from.as_slice().get(span.from..span.to)
    }

    /// Put the values themselves into the new row, for somebody who reads it.
    pub fn restore(&self, row: &mut [Value]) -> Result<(), SqlError> {
        for span in &self.spans {
            let bytes = self.at(span.column).ok_or_else(crate::corrupt)?;
            *row.get_mut(span.column).ok_or_else(crate::corrupt)? = codec::single(bytes)?;
        }
        Ok(())
    }
}

impl Getter<'_> {
    /// Fills in the columns of a row that `read` was told not to decode.
    /// `columns` pairs each of them with a column of the new row, in ascending
    /// order. A long value stays in the answer, and `row` gets an empty text
    /// in its place, which only says that it isn't NULL. None if the row has
    /// to be read as a whole: it isn't in an image, or it is from before the
    /// last of these columns.
    pub fn keep(&mut self, tid: Tid, columns: &[(usize,usize)], row: &mut [Value]) -> Result<Option<Kept>, SqlError> {
        let Some(from) = self.held(tid)? else { return Ok(None); };
        let Some(spans) = codec::spans(from.as_slice(),columns,row)? else { return Ok(None); };
        Ok(Some(Kept { from,spans }))
    }
}

impl Txn {
    /// `insert_many` for rows that get long values as they are stored.
    pub fn insert_kept(&mut self, rel: u32, rows: &[(&[Value],Option<&Kept>)]) -> Result<Vec<Tid>, SqlError> {
        let xmin = self.row_xid()?;
        let mut encoded = Vec::with_capacity(rows.len());
        let mut retry = codec::Retry::default();
        for (row,kept) in rows {
            let plain = self.plain_columns(rel);
            encoded.push(Arc::new(match kept {
                Some(kept) => codec::encode_kept(row,xmin,plain,kept,&mut retry)?,
                None => codec::encode_stamped(row,xmin,plain)?,
            }));
        }
        self.declare()?;
        self.insert_bytes(rel,encoded)
    }
}

#[cfg(test)]
mod tests {
    use crate::relay_tests::{number, ok, row, values, Case};
    use types::Value;

    /// Rows in an image and rows of the transaction itself give the new rows
    /// the packed values that they have, and the same rows as decoding does.
    #[test]
    fn packed_values_go_on_as_they_are() {
        let case = Case::new(&crate::tests::scratch("kept"));
        let root = case.root();
        // `packs` looks at the first rows, and here and there at others.
        let first = case.stored().0.first().map(|r| (r.0, number(&r.1)));
        let Some((first, n)) = first else { panic!("no rows"); };
        let theirs = case.other(&root, |tx| {
            case.set(tx, first, n, 70_000, 3000);
            for (n, pad) in [(70_001, 9000), (70_002, 40), (70_003, 2500)] { case.add(tx, n, pad); } });
        let mut tx = case.start(&theirs);
        case.add(&mut tx, 70_004, 5000);
        assert!(ok(tx.packs(case.rel, &[1])) && !ok(tx.packs(case.rel, &[0])));
        let before = case.read(&mut tx);
        let (mut new, mut kinds) = (Vec::new(), Vec::new());
        let mut getter = ok(tx.getter(case.rel));
        for (tid, old) in &before.0 {
            // The second column was left out, and goes to the second and third.
            let mut short = vec![old[0].clone(), Value::Null];
            let Some(kept) = ok(getter.keep(*tid, &[(1, 1), (1, 2)], &mut short)) else { panic!("not in the image"); };
            let Value::Text(text) = &old[1] else { panic!("no text"); };
            assert!((kept.size() > 0) == (text.len() >= crate::LONG) && kept.size() < 1000);
            assert!(short[1] == if kept.size() > 0 { Value::Text(String::new()) } else { old[1].clone() });
            let id = Value::Int4(number(old) + 200_000);
            let mut whole = vec![id.clone(), short[1].clone(), short[1].clone()];
            let row = whole.clone();
            ok(kept.restore(&mut whole));
            assert!(whole == [id, old[1].clone(), old[1].clone()]);
            if kept.size() > 0 { kinds.push(text.len()); }
            new.push((row, kept, whole));
            // A column that the row was stored without.
            assert!(ok(getter.keep(*tid, &[(1, 0), (2, 1)], &mut short)).is_none());
        }
        drop(getter);
        kinds.sort();
        assert!(kinds == [2500, 3000, 5000, 9000]);
        let rows: Vec<_> = new.iter().map(|(row, kept, _)| (row.as_slice(), Some(kept))).collect();
        let tids = ok(tx.insert_kept(case.rel, &rows));
        let decoded = ok(tx.insert_many(case.rel, &new.iter().map(|n| n.2.as_slice()).collect::<Vec<_>>()));
        for (tids, (_, _, row)) in tids.iter().zip(&decoded).map(|t| [*t.0, *t.1]).zip(&new) {
            for tid in tids { assert!(ok(tx.membership(case.rel, case.index, &row[..1], tid, true))); }
        }
        let mut getter = ok(tx.getter(case.rel));
        for (n, (a, b)) in tids.iter().zip(&decoded).enumerate() {
            let one = ok(getter.stored(*a)).map(<[u8]>::to_vec);
            assert!(one.is_some() && one == ok(getter.stored(*b)).map(<[u8]>::to_vec));
            let mut read = Vec::new();
            assert!(ok(getter.read(*a, &[], &mut read)) && Some(&read) == new.get(n).map(|n| &n.2));
        }
        drop(getter);
        let last = case.commit(&theirs, &mut tx);
        assert!(values(&case.stored()).iter().any(|r| *r == row(70_003, 2500)));
        drop((last, tx));
    }

    /// Values that didn't pack go on as they are too, but the first ones are
    /// tried again: if they pack now, as those from before 0.7.0 do, so are
    /// the others.
    #[test]
    fn long_values_that_are_plain_go_on_too() {
        let mut n = 1u64;
        let mut noise = |length: usize| -> String { (0..length).map(|_| {
            n = n.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            char::from(33 + ((n >> 33) % 90) as u8)
        }).collect() };
        let case = Case::new(&crate::tests::scratch("kept_plain"));
        let mut tx = case.start(&case.root());
        for texts in [(0..40).map(|_| noise(2500)).collect::<Vec<_>>(), (0..40).map(|_| "again ".repeat(500)).collect()] {
            let packs = texts.first().map_or(false, |t| t.starts_with("again"));
            let rows: Vec<Vec<Value>> = texts.iter().zip(0..).map(|(t, i)| vec![Value::Int4(500_000 + i), Value::Text(t.clone())]).collect();
            let rows: Vec<&[Value]> = rows.iter().map(Vec::as_slice).collect();
            // As a build without packed values stores them.
            tx.keep_plain(case.rel, vec![false, true]);
            let old = ok(tx.insert_many(case.rel, &rows));
            tx.keep_plain(case.rel, Vec::new());
            let direct = ok(tx.insert_many(case.rel, &rows));
            let (mut kept, mut getter) = (Vec::new(), ok(tx.getter(case.rel)));
            for tid in &old {
                let mut short = vec![Value::Null, Value::Null];
                let Some(k) = ok(getter.keep(*tid, &[(0, 0), (1, 1)], &mut short)) else { panic!("not there"); };
                assert!(k.size() > 2500 && short.get(1) == Some(&Value::Text(String::new())));
                kept.push((short, k));
            }
            drop(getter);
            let new = ok(tx.insert_kept(case.rel, &kept.iter().map(|(r, k)| (r.as_slice(), Some(k))).collect::<Vec<_>>()));
            let mut getter = ok(tx.getter(case.rel));
            for (a, b) in new.iter().zip(&direct) {
                let one = ok(getter.stored(*a)).map(<[u8]>::to_vec);
                assert!(one.is_some() && one == ok(getter.stored(*b)).map(<[u8]>::to_vec));
                assert!(one.map_or(false, |r| (r.len() < 500) == packs));
            }
        }
    }
}
