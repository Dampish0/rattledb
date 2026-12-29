//! A definition that says which UPDATE gave the values that shorter rows lack,
//! and what becomes of one with damaged bytes.
use engine::Engine;
use types::SqlError;

/// All rows of a query, their values joined with `|`.
fn asked(db: &mut Engine, text: &str) -> Result<Vec<String>,SqlError> {
    let mut rows = Vec::new();
    for s in sql::parse(text)? {
        rows = db.execute(&s)?.rows.iter().map(|r| r.iter().map(|v| v.clone().unwrap_or_default()).collect::<Vec<_>>().join("|")).collect();
    }
    Ok(rows)
}

fn done<T>(r: Result<T,SqlError>) -> T {
    match r { Ok(v) => v, Err(e) => panic!("{:?}",e) }
}

/// Store the bytes as the table's definition and open the database anew.
fn with(store: &store::Store, oid: u32, bytes: &[u8]) -> Result<Engine,SqlError> {
    let mut tx = store.begin()?;
    tx.catalog_put(oid,bytes)?;
    tx.commit()?;
    Engine::from_store(store.in_space(store.space()),None)
}

#[test]
fn definitions_with_fills() {
    let dir = match std::env::var("TEST_TMPDIR") { Ok(d) => format!("{}/fills",d), Err(_) => panic!("missing TEST_TMPDIR") };
    let mut db = done(Engine::open(&dir,store::Options::default()));
    done(asked(&mut db,"create table t(id int, name text); insert into t values (1,'a'),(2,'b'); \
        alter table t add c int default 5, add d text default 'old'; insert into t values (3,'c',6,'new')"));
    assert!(done(asked(&mut db,"select id, c, d from t order by id")) == ["1|5|old","2|5|old","3|6|new"]);
    let store = { let s = done(db.store()); s.in_space(s.space()) };
    let mut tx = done(store.begin());
    // The trailer is the end: version, first flags, second flags, two values.
    let mark = [2u8,0,2];
    let own = done(tx.catalog_scan()).into_iter().filter(|(_,b)| b.windows(3).any(|w| w == mark) && b.windows(3).any(|w| w == b"old")).next_back();
    let Some((oid,plain)) = own else { panic!("no definition"); };
    done(tx.commit());
    let Some(at) = plain.windows(3).rposition(|w| w == mark) else { panic!("no trailer"); };
    let trailer = |more: u8, ids: &[u32]| {
        let mut b = plain.clone();
        if let Some(x) = b.get_mut(at.saturating_add(2)) { *x = more; }
        for id in ids { b.extend_from_slice(&id.to_le_bytes()); }
        b
    };
    let query = "select id, c, d, xmin from t order by id";
    // The rows' own IDs, and then that of an UPDATE where it is the last one.
    let before = done(asked(&mut db,query));
    let good = trailer(6,&[0,4_000]);
    let mut db = done(with(&store,oid,&good));
    let now = done(asked(&mut db,query));
    assert!(now.first().map(String::as_str) == Some("1|5|old|4000") && now.get(1).map(String::as_str) == Some("2|5|old|4000"), "{:?}", now);
    assert!(now.get(2) == before.get(2), "{:?} {:?}", now, before);
    // Written again as it was read.
    done(asked(&mut db,"alter table t rename name to label"));
    assert!(done(asked(&mut db,query)) == now);
    drop(db);
    // Without the values, with none that an UPDATE put there, with too few
    // IDs or too many, and with a flag that nobody knows.
    for bad in [trailer(4,&[0,4_000]),trailer(6,&[0,0]),trailer(6,&[4_000]),trailer(6,&[0,4_000,1]),trailer(2,&[0,4_000]),trailer(14,&[0,4_000])] {
        assert!(with(&store,oid,&bad).is_err());
    }
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = |below: usize| {
        seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
        usize::try_from(seed >> 1).unwrap_or(0) % below.max(1)
    };
    let mut opened = 0;
    for round in 0..3_000 {
        let mut bytes = good.clone();
        // Mostly in the trailer, which is new.
        let from = if round % 4 == 0 { 0 } else { at };
        for _ in 0..=random(3) {
            let i = from.saturating_add(random(bytes.len().saturating_sub(from)));
            match random(4) {
                0 => bytes.truncate(i),
                1 => bytes.insert(i.min(bytes.len()),u8::try_from(random(256)).unwrap_or(0)),
                _ => if let Some(b) = bytes.get_mut(i) { *b = u8::try_from(random(256)).unwrap_or(0); },
            }
        }
        // An error or an answer, but nothing that ends the server.
        if let Ok(mut db) = with(&store,oid,&bytes) {
            opened += 1;
            let _ = asked(&mut db,query);
            let _ = asked(&mut db,"update t set c = 1 where id = 1");
        }
    }
    assert!(opened > 100, "{}", opened);
    let mut db = done(with(&store,oid,&good));
    assert!(done(asked(&mut db,"select count(*), min(c), max(d) from t")).len() == 1);
}
