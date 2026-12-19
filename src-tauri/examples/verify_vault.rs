//! Operator utility. Default is a read-only audit. Use --migrate only with the
//! application closed after taking an independently verified backup.
#![cfg(not(test))]
#[allow(dead_code)]
mod vault {
    include!("../src/database/vault.rs");
}
use rusqlite::{Connection, OpenFlags};
use std::path::PathBuf;

fn counts(c: &Connection) -> Result<(i64, i64, i64), String> {
    c.query_row("SELECT (SELECT count(*) FROM clipboard_items), (SELECT count(*) FROM groups), (SELECT count(*) FROM settings)", [], |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).map_err(|_|"schema check failed".into())
}
fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if !(args.len() == 1 || (args.len() == 2 && args[1] == "--migrate")) {
        return Err("usage: verify_vault PATH [--migrate]".into());
    }
    let db = PathBuf::from(&args[0]);
    if !db.is_absolute() || !db.is_file() {
        return Err("missing database".into());
    }
    let ro = OpenFlags::SQLITE_OPEN_READ_ONLY;
    let mut source = None;
    let key = if args.len() == 2 {
        let c = Connection::open_with_flags(&db, ro).map_err(|_| "open source")?;
        source = Some(counts(&c)?);
        drop(c);
        vault::prepare(&db)?
    } else {
        vault::key_for(&db, false)?
    };
    let c = vault::open(&db, &key, ro)?;
    vault::integrity(&c, true)?;
    let totals = counts(&c)?;
    if source.is_some_and(|old| old != totals) {
        return Err("migration totals do not match".into());
    }
    if Connection::open_with_flags(&db, ro)
        .map_err(|_| "unable to test unkeyed access")?
        .prepare("SELECT * FROM clipboard_items LIMIT 0")
        .is_ok()
    {
        return Err("unkeyed access succeeded".into());
    }
    println!(
        "integrity=ok unkeyed=blocked items={} groups={} settings={}",
        totals.0, totals.1, totals.2
    );
    Ok(())
}
