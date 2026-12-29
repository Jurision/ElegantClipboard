// Windows-only storage. Only the key envelope may be read before authentication.
// The SQLCipher key is never stored in settings (settings can be synced).
use rusqlite::{Connection, OpenFlags, params};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use windows::Win32::{
    Foundation::{HLOCAL, LocalFree},
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};
use zeroize::{Zeroize, Zeroizing};

type Result<T> = std::result::Result<T, String>;
pub(crate) type Key = Zeroizing<String>;
const HEADER: &[u8] = b"SQLite format 3\0";
const LOCKED: &str = "无法解锁历史数据库，请保留原文件和 .dpapi 文件，使用原 Windows 账户恢复";
const INVALID: &str = "数据库完整性检查未通过，已停止替换";
fn io<T>(r: std::io::Result<T>) -> Result<T> {
    r.map_err(|e| format!("数据库文件操作失败 ({:?})", e.kind()))
}
fn sql<T>(r: rusqlite::Result<T>) -> Result<T> {
    r.map_err(|e| format!("数据库操作失败 ({:?})", e.sqlite_error_code()))
}

/// DPAPI uses the current user's profile. Both input and output are wiped on drop.
pub(crate) fn dpapi(data: &mut [u8], decrypt: bool) -> Result<Zeroizing<Vec<u8>>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len().try_into().map_err(|_| LOCKED)?,
        pbData: data.as_mut_ptr(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: the buffers remain valid during the call. Windows allocates the
    // returned blob with LocalAlloc; release it exactly once after copying.
    unsafe {
        if decrypt {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptProtectData(
                &input,
                windows::core::PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
        .map_err(|_| LOCKED)?;
        if out.pbData.is_null() {
            return Err(LOCKED.into());
        }
        let bytes = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let result = Zeroizing::new(bytes.to_vec());
        bytes.zeroize();
        let _ = LocalFree(Some(HLOCAL(out.pbData.cast())));
        Ok(result)
    }
}
pub(crate) fn envelope(db: &Path) -> PathBuf {
    db.with_added_extension("dpapi")
}
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = io(fs::File::create_new(path))?;
    io(f.write_all(bytes))?;
    io(f.sync_all())
}
pub(crate) fn key_for(path: &Path, allow_new: bool) -> Result<Key> {
    let file = envelope(path);
    if !io(file.try_exists())? {
        if !allow_new {
            return Err(LOCKED.into());
        }
        let mut raw = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut raw[..]).map_err(|_| "系统随机数不可用")?;
        let wrapped = dpapi(&mut raw[..], false)?;
        write_new(&file, &wrapped)?;
    }
    let mut wrapped = io(fs::read(&file))?;
    let raw = dpapi(&mut wrapped, true)?;
    if raw.len() != 32 {
        return Err(LOCKED.into());
    }
    // The SQLCipher raw-key notation avoids password derivation for a random 256-bit key.
    use std::fmt::Write;
    let mut k = Zeroizing::new(String::with_capacity(67));
    k.push_str("x'");
    for b in raw.iter() {
        write!(&mut *k, "{b:02x}").unwrap()
    }
    k.push('\'');
    Ok(k)
}

fn plaintext(path: &Path) -> Result<bool> {
    let mut h = [0; 16];
    io(io(fs::File::open(path))?.read_exact(&mut h))?;
    Ok(h == HEADER)
}

fn check_driver(c: &Connection) -> Result<()> {
    let version: String = c
        .query_row("PRAGMA cipher_version", [], |r| r.get(0))
        .map_err(|_| "SQLCipher 不可用")?;
    if version.is_empty() {
        return Err("缺少数据库加密支持".into());
    }
    sql(c.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF;"))?;
    Ok(())
}
pub(crate) fn open(path: &Path, key: &str, flags: OpenFlags) -> Result<Connection> {
    if key.is_empty() {
        return Err(LOCKED.into());
    }
    // A failed writable open can still checkpoint a leftover WAL on close.
    // Authenticate read-only before allowing SQLite to touch existing pages.
    if flags.contains(RW) && !flags.contains(OpenFlags::SQLITE_OPEN_CREATE) {
        drop(open(path, key, RO)?);
    }
    let c = io_sql_open(path, flags)?;
    // SAFETY: sqlite3_key copies key bytes before returning. Use the C API so even
    // errors and statement traces cannot include the key in a SQL statement.
    let ret = unsafe {
        rusqlite::ffi::sqlite3_key(
            c.handle(),
            key.as_ptr().cast(),
            key.len().try_into().map_err(|_| LOCKED)?,
        )
    };
    if ret != rusqlite::ffi::SQLITE_OK {
        return Err(LOCKED.into());
    }
    check_driver(&c)?;
    c.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
        .map_err(|_| LOCKED)?;
    Ok(c)
}
fn io_sql_open(path: &Path, flags: OpenFlags) -> Result<Connection> {
    sql(Connection::open_with_flags(
        path,
        flags | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ))
}
const RW: OpenFlags = OpenFlags::SQLITE_OPEN_READ_WRITE;
const RO: OpenFlags = OpenFlags::SQLITE_OPEN_READ_ONLY;

pub(crate) fn integrity(c: &Connection, encrypted: bool) -> Result<()> {
    let result: String = sql(c.query_row("PRAGMA integrity_check", [], |r| r.get(0)))?;
    if result != "ok" {
        return Err(INVALID.into());
    }
    if encrypted {
        let mut q = sql(c.prepare("PRAGMA cipher_integrity_check"))?;
        if sql(sql(q.query([]))?.next())?.is_some() {
            return Err(INVALID.into());
        }
    }
    Ok(())
}
fn checkpoint(c: &Connection) -> Result<()> {
    let mode: String = sql(c.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0)))?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err("数据库忙，暂不能安全替换".into());
    }
    Ok(())
}
fn standalone(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        if io(Path::new(&p).try_exists())? {
            return Err("检测到活动数据库日志，停止迁移".into());
        }
    }
    Ok(())
}

/// Verify every user table including hidden settings, revisions and binary payloads.
/// Only boolean results leave SQLite; no user text is included in diagnostics.
fn compare(c: &Connection) -> Result<()> {
    let mut q=sql(c.prepare("SELECT name FROM main.sqlite_schema WHERE type='table' AND (name NOT LIKE 'sqlite_%' OR name='sqlite_sequence')"))?;
    let mut rows = sql(q.query([]))?;
    while let Some(r) = sql(rows.next())? {
        let name: String = sql(r.get(0))?;
        let id = format!("\"{}\"", name.replace('"', "\"\""));
        let query = format!(
            "SELECT (SELECT count(*) FROM main.{id})=(SELECT count(*) FROM sealed.{id})
            AND NOT EXISTS(SELECT * FROM main.{id} EXCEPT SELECT * FROM sealed.{id})
            AND NOT EXISTS(SELECT * FROM sealed.{id} EXCEPT SELECT * FROM main.{id})"
        );
        if !sql(c.query_row(&query, [], |r| r.get::<_, bool>(0)))? {
            return Err(INVALID.into());
        }
    }
    Ok(())
}

/// Produce a single self-contained encrypted file, never a plaintext TEMP backup.
pub(crate) fn export(c: &Connection, dest: &Path, key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(LOCKED.into());
    }
    check_driver(c)?;
    standalone(dest)?;
    write_new(dest, &[])?;
    let result = (|| {
        sql(c.execute(
            "ATTACH DATABASE ?1 AS sealed KEY ?2",
            params![dest.to_str().ok_or("无效路径")?, key],
        ))?;
        let copy = (|| {
            sql(c.execute_batch(
                "PRAGMA sealed.journal_mode=DELETE; PRAGMA sealed.synchronous=FULL;",
            ))?;
            sql(c.query_row("SELECT sqlcipher_export('sealed')", [], |_| Ok(())))?;
            for k in ["user_version", "application_id"] {
                let value: i64 = sql(c.pragma_query_value(None, k, |r| r.get(0)))?;
                sql(c.execute_batch(&format!("PRAGMA sealed.{k}={value}")))?;
            }
            compare(c)
        })();
        let detached = sql(c.execute_batch("DETACH DATABASE sealed"));
        copy?;
        detached?;
        standalone(dest)?;
        if plaintext(dest)? {
            return Err(INVALID.into());
        }
        let reopened = open(dest, key, RO)?;
        integrity(&reopened, true)
    })();
    if result.is_err() {
        let _ = fs::remove_file(dest);
    }
    result
}

pub(crate) fn temp(path: &Path) -> PathBuf {
    path.with_added_extension(format!("{}.tmp", uuid::Uuid::new_v4()))
}

/// Commit only after independent reopen, logical equality and authentication.
/// Never delete the original before replacement. All siblings are on the same volume.
fn replace(source: &Path, dest: &Path) -> Result<()> {
    standalone(source)?;
    standalone(dest)?;
    io(fs::OpenOptions::new().write(true).open(source))?
        .sync_all()
        .map_err(|_| INVALID)?;
    io(fs::rename(source, dest))
}

/// Migrate a legacy database with its committed WAL. A failure leaves the old
/// database readable and the next startup can repeat the conversion.
pub(crate) fn prepare(path: &Path) -> Result<Key> {
    let exists = io(path.try_exists())?;
    let legacy = exists && plaintext(path)?;
    if !exists {
        standalone(path)?;
        if io(envelope(path).try_exists())? {
            return Err("数据库丢失，保留密钥并从备份恢复".into());
        }
    }
    let key = key_for(path, !exists || legacy)?;
    if legacy {
        let old = io_sql_open(path, RW)?;
        check_driver(&old)?;
        checkpoint(&old)?;
        integrity(&old, false)?;
        let stage = temp(path);
        export(&old, &stage, &key)?;
        drop(old);
        // An encrypted snapshot before schema upgrades doubles as an emergency restore point.
        let snapshot = path.with_added_extension(format!("before-{}", uuid::Uuid::new_v4()));
        io(fs::copy(&stage, &snapshot))?;
        io(fs::copy(envelope(path), envelope(&snapshot)))?;
        integrity(&open(&snapshot, &key_for(&snapshot, false)?, RO)?, true)?;
        replace(&stage, path)?;
    } else if !exists {
        let create = (|| {
            let stage = temp(path);
            let db = open(&stage, &key, RW | OpenFlags::SQLITE_OPEN_CREATE)?;
            sql(db.execute_batch("PRAGMA user_version=0"))?;
            drop(db);
            if plaintext(&stage)? {
                return Err(INVALID.into());
            }
            integrity(&open(&stage, &key, RO)?, true)?;
            replace(&stage, path)
        })();
        if create.is_err() && !path.exists() {
            let _ = fs::remove_file(envelope(path));
        }
        create?;
    }
    Ok(key)
}

pub(crate) fn portable(password: &str) -> Result<Key> {
    if password.trim().chars().count() < 12 || password.len() > 1024 || password.contains('\0') {
        return Err("备份密码至少 12 个字符".into());
    }
    // Domain prefix keeps user-supplied strings in SQLCipher's passphrase mode.
    Ok(Zeroizing::new(format!(
        "ElegantClipboard-backup-v1:{password}"
    )))
}

pub(crate) struct Scratch(pub PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Convert an old plaintext ZIP in memory or unlock a portable SQLCipher backup.
/// An invalid passphrase never stages a replacement or modifies current media.
pub(crate) fn from_archive(
    path: &Path,
    mut bytes: Zeroizing<Vec<u8>>,
    password: &str,
) -> Result<Scratch> {
    let input = Scratch(temp(path));
    let conn = if bytes.starts_with(HEADER) {
        if !password.is_empty() || bytes.len() < 100 {
            return Err("旧版备份请留空密码".into());
        }
        // The old backup used the SQLite backup API. Its standalone image can
        // retain WAL header flags even though it has no WAL file.
        bytes[18] = 1;
        bytes[19] = 1;
        let mut c = sql(Connection::open_in_memory())?;
        sql(c.deserialize_read_exact("main", &bytes[..], bytes.len(), true))?;
        c
    } else {
        write_new(&input.0, &bytes)?;
        open(&input.0, &portable(password)?, RW).map_err(|_| "备份密码错误或文件损坏")?
    };
    check_driver(&conn)?;
    integrity(&conn, !bytes.starts_with(HEADER))?;
    sql(conn.prepare("SELECT id,content_type,text_content FROM clipboard_items LIMIT 0"))?;
    sql(conn.prepare("SELECT key,value FROM settings LIMIT 0"))?;
    let result = Scratch(temp(path));
    export(&conn, &result.0, &key_for(path, false)?)?;
    Ok(result)
}

/// Run only at startup before opening long-lived reader and writer connections.
pub(crate) fn apply_import(path: &Path) -> Result<()> {
    let pending = path.with_added_extension("import");
    if !io(pending.try_exists())? {
        return Ok(());
    }
    let key = prepare(path)?;
    let old = open(path, &key, RW)?;
    checkpoint(&old)?;
    let stage = if plaintext(&pending)? {
        Some(from_archive(
            path,
            Zeroizing::new(io(fs::read(&pending))?),
            "",
        )?)
    } else {
        None
    };
    let candidate = stage.as_ref().map(|s| s.0.as_path()).unwrap_or(&pending);
    let db = open(candidate, &key, RO)?;
    integrity(&db, true)?;
    sql(db.prepare("SELECT id,content_type,text_content FROM clipboard_items LIMIT 0"))?;
    drop(db);
    let saved = path.with_added_extension(format!("before-import-{}", uuid::Uuid::new_v4()));
    export(&old, &saved, &key)?;
    io(fs::copy(envelope(path), envelope(&saved)))?;
    drop(old);
    replace(candidate, path)?;
    if stage.is_some() {
        io(fs::remove_file(&pending))?
    }
    Ok(())
}

/// Data-folder moves capture one consistent snapshot including WAL, with its
/// own user-bound key. Never mix a new database with an existing destination key.
pub(crate) fn migrate_to(source: &Path, destination: &Path) -> Result<u64> {
    if io(destination.try_exists())? || io(envelope(destination).try_exists())? {
        return Err("目标已有数据库，请选择空目录或直接使用已有数据".into());
    }
    let c = open(source, &key_for(source, false)?, RW)?;
    let k = key_for(destination, true)?;
    let stage = Scratch(temp(destination));
    if let Err(e) = export(&c, &stage.0, &k).and_then(|_| replace(&stage.0, destination)) {
        let _ = fs::remove_file(envelope(destination));
        return Err(e);
    }
    Ok(io(fs::metadata(destination))?.len())
}

#[cfg(test)]
mod tests {
    mod private_clipboard;

    #[test]
    fn search_five_thousand_rows_before_and_after() {
        use std::time::Instant;
        let sample = Fixture::new();
        let p = sample.path();
        let write = Connection::open(&p).unwrap();
        Database::configure_connection(&write, false).unwrap();
        write.execute_batch(SCHEMA_SQL).unwrap();
        write.execute_batch("WITH RECURSIVE rows(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM rows WHERE i<5000)
            INSERT INTO clipboard_items(content_type,text_content,preview,content_hash,semantic_hash)
            SELECT 'text','sample 搜索数据 '||i,'item '||i,'hash'||i,'content'||i FROM rows").unwrap();
        let read = io_sql_open(&p, RO).unwrap();
        Database::configure_connection(&read, true).unwrap();
        let baseline = Database {
            write_conn: std::sync::Arc::new(parking_lot::Mutex::new(write)),
            read_conn: std::sync::Arc::new(parking_lot::Mutex::new(read)),
            db_path: p.clone(),
        };
        let bench = |db: Database| {
            let repo = ClipboardRepository::new(&db);
            let mut times = Vec::new();
            for i in 0..31 {
                let start = Instant::now();
                let results = repo
                    .list(QueryOptions {
                        search: Some("搜索数据 49".into()),
                        limit: Some(30),
                        ..Default::default()
                    })
                    .unwrap();
                assert_eq!(results.len(), 30);
                if i > 0 {
                    times.push(start.elapsed().as_micros());
                }
            }
            times.sort_unstable();
            (times[15], times[28])
        };
        let before = bench(baseline);
        let after = bench(sample.db());
        println!("Search 5000 median/p95 microseconds before={before:?} after={after:?}");
    }

    use super::*;
    use crate::database::{
        ClipboardRepository, Database, NewClipboardItem, QueryOptions, SCHEMA_SQL,
        SettingsRepository,
    };
    use crate::webdav::{SyncOptions, export_sync_data, import_sync_data};
    const CONTENT: &str = "fixture 搜索_100% only 🧪";
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("测试 vault '{}'", uuid::Uuid::new_v4()));
            fs::create_dir(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> PathBuf {
            self.0.join("clipboard.db")
        }
        fn db(&self) -> Database {
            Database::new(self.path()).unwrap()
        }
        fn legacy(&self) -> Connection {
            let c = Connection::open(self.path()).unwrap();
            c.execute_batch(SCHEMA_SQL).unwrap();
            c.execute(
                "INSERT INTO settings(key,value) VALUES('fixture',?1)",
                [CONTENT],
            )
            .unwrap();
            c.execute("INSERT INTO groups(id,name) VALUES(8,'演示')", [])
                .unwrap();
            c.execute("INSERT INTO clipboard_items(id,content_type,text_content,html_content,preview,content_hash,semantic_hash,group_id,is_pinned,is_favorite)
            VALUES(42,'html',?1,'<b>rich</b>',?1,'a','b',8,1,1)",[CONTENT]).unwrap();
            c.execute_batch("PRAGMA user_version=7; UPDATE sqlite_sequence SET seq=57 WHERE name='clipboard_items'").unwrap();
            c
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn add(db: &Database) {
        let repo = ClipboardRepository::new(db);
        repo.insert(NewClipboardItem {
            text_content: Some(CONTENT.into()),
            preview: Some(CONTENT.into()),
            content_hash: "fake-hash".into(),
            semantic_hash: "fake-semantic".into(),
            byte_size: CONTENT.len() as i64,
            ..Default::default()
        })
        .unwrap();
    }
    fn verify_search(db: &Database) {
        let repo = ClipboardRepository::new(db);
        let rows = repo
            .list(QueryOptions {
                search: Some("搜索_100%".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text_content.as_deref(), Some(CONTENT));
        assert_eq!(
            repo.get_by_id(rows[0].id)
                .unwrap()
                .unwrap()
                .text_content
                .as_deref(),
            Some(CONTENT)
        );
    }
    #[test]
    fn interrupted_write_recovers_committed_rows() {
        let key = "EC_TEST_WAL_CHILD_UUID";
        if let Ok(id) = std::env::var(key) {
            let path = std::env::temp_dir().join(format!(
                "测试 vault '{}'",
                uuid::Uuid::parse_str(&id).unwrap()
            ));
            let db = Database::new(path.join("clipboard.db")).unwrap();
            add(&db);
            db.write_connection()
                .lock()
                .execute_batch("BEGIN IMMEDIATE; DELETE FROM clipboard_items;")
                .unwrap();
            std::process::exit(73);
        }
        let dir = Fixture::new();
        let id = dir
            .0
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .split('\'')
            .nth(1)
            .unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("interrupted_write_recovers_committed_rows")
            .env(key, id)
            .status()
            .unwrap();
        assert_eq!(result.code(), Some(73));
        verify_search(&dir.db());
    }

    #[test]
    fn wal_restart_and_vacuum() {
        let dir = Fixture::new();
        {
            let db = dir.db();
            add(&db);
            verify_search(&db);
            db.vacuum().unwrap();
            assert!(!plaintext(&dir.path()).unwrap());
            assert!(dir.0.join("clipboard.db-wal").exists());
            for p in fs::read_dir(&dir.0).unwrap() {
                let b = fs::read(p.unwrap().path()).unwrap();
                assert!(!b.windows(CONTENT.len()).any(|w| w == CONTENT.as_bytes()));
            }
        }
        let db = dir.db();
        verify_search(&db);
        assert!(
            Connection::open(dir.path())
                .unwrap()
                .prepare("SELECT * FROM clipboard_items")
                .is_err()
        );
    }
    #[test]
    fn migrate_wal_legacy_and_preserve_groups_favorites_and_sequence() {
        let dir = Fixture::new();
        let old = dir.legacy();
        old.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; INSERT INTO settings(key,value) VALUES('last','wal')").unwrap();
        // Simulate committed frames left by an abrupt shutdown without killing a process.
        let copy = Fixture::new();
        for ext in ["clipboard.db", "clipboard.db-wal"] {
            fs::copy(dir.0.join(ext), copy.0.join(ext)).unwrap();
        }
        drop(old);
        let db = copy.db();
        let repo = ClipboardRepository::new(&db);
        let item = repo.get_by_id(42).unwrap().unwrap();
        assert!(item.is_favorite && item.is_pinned && item.group_id == Some(8));
        assert_eq!(item.html_content.as_deref(), Some("<b>rich</b>"));
        let settings = SettingsRepository::new(&db);
        assert_eq!(settings.get("last").unwrap().as_deref(), Some("wal"));
        assert_eq!(settings.get("fixture").unwrap().as_deref(), Some(CONTENT));
        let r = db.read_connection();
        let c = r.lock();
        assert_eq!(
            c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            7
        );
        assert_eq!(
            c.query_row(
                "SELECT seq FROM sqlite_sequence WHERE name='clipboard_items'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            57
        );
        assert!(!plaintext(&copy.path()).unwrap());
    }
    #[test]
    fn missing_wrong_or_corrupt_envelope_is_not_recreated() {
        let a = Fixture::new();
        let b = Fixture::new();
        add(&a.db());
        drop(b.db());
        let p = envelope(&a.path());
        let good = fs::read(&p).unwrap();
        let before = fs::read(a.path()).unwrap();
        fs::remove_file(&p).unwrap();
        assert!(Database::new(a.path()).is_err());
        assert!(!p.exists());
        for wrong in [vec![0u8; 10], fs::read(envelope(&b.path())).unwrap()] {
            fs::write(&p, wrong).unwrap();
            assert!(Database::new(a.path()).is_err());
        }
        assert!(fs::read(a.path()).unwrap() == before);
        fs::write(p, good).unwrap();
        verify_search(&a.db());
    }
    #[test]
    fn garbage_is_never_adopted() {
        let f = Fixture::new();
        fs::write(f.path(), b"an invalid database file").unwrap();
        assert!(Database::new(f.path()).is_err());
        assert_eq!(fs::read(f.path()).unwrap(), b"an invalid database file");
        assert!(!envelope(&f.path()).exists());
    }
    #[test]
    fn protected_export_wrong_password_and_import_into_other_profile() {
        let a = Fixture::new();
        let b = Fixture::new();
        let password = uuid::Uuid::new_v4().to_string();
        let copy = a.0.join("export.db");
        {
            let db = a.db();
            add(&db);
            db.write_connection().lock().execute_batch("INSERT INTO groups(id,name) VALUES(42,'Sample');INSERT INTO settings(key,value) VALUES('synthetic_test','preserved'); UPDATE clipboard_items SET is_favorite=1,group_id=42;").unwrap();
            export(
                &db.write_connection().lock(),
                &copy,
                &portable(&password).unwrap(),
            )
            .unwrap();
        }
        assert!(!plaintext(&copy).unwrap());
        let bytes = || Zeroizing::new(fs::read(&copy).unwrap());
        drop(b.db());
        assert!(from_archive(&b.path(), bytes(), &uuid::Uuid::new_v4().to_string()).is_err());
        assert!(!b.path().with_added_extension("import").exists());
        let s = from_archive(&b.path(), bytes(), &password).unwrap();
        fs::rename(&s.0, b.path().with_added_extension("import")).unwrap();
        apply_import(&b.path()).unwrap();
        let restored = b.db();
        {
            let lock = restored.write_connection();
            let conn = lock.lock();
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM clipboard_items c JOIN groups g ON c.group_id=g.id WHERE g.name='Sample' AND c.is_favorite=1",[],|r| r.get::<_,i64>(0)).unwrap(),1);
            assert_eq!(
                conn.query_row(
                    "SELECT value FROM settings WHERE key='synthetic_test'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                "preserved"
            );
            conn.execute("UPDATE clipboard_items SET group_id=NULL", [])
                .unwrap();
        }
        verify_search(&restored);
    }
    #[test]
    fn legacy_zip_database_is_rekeyed_before_staging() {
        let a = Fixture::new();
        let b = Fixture::new();
        drop(a.legacy());
        drop(b.db());
        let stage =
            from_archive(&b.path(), Zeroizing::new(fs::read(a.path()).unwrap()), "").unwrap();
        assert!(!plaintext(&stage.0).unwrap());
        fs::rename(&stage.0, b.path().with_added_extension("import")).unwrap();
        apply_import(&b.path()).unwrap();
        assert!(
            ClipboardRepository::new(&b.db())
                .get_by_id(42)
                .unwrap()
                .is_some()
        );
    }
    #[test]
    fn data_move_keeps_source_and_independent_destination() {
        let a = Fixture::new();
        let b = Fixture::new();
        let db = a.db();
        add(&db);
        migrate_to(&a.path(), &b.path()).unwrap();
        assert!(migrate_to(&a.path(), &b.path()).is_err());
        verify_search(&b.db());
        verify_search(&db);
        assert!(
            key_for(&a.path(), false).unwrap().as_str()
                != key_for(&b.path(), false).unwrap().as_str()
        );
    }
    #[test]
    fn webdav_payload_roundtrip_uses_independent_local_keys() {
        let a = Fixture::new();
        let b = Fixture::new();
        let db = a.db();
        add(&db);
        SettingsRepository::new(&db)
            .set("fixture-sync", "yes")
            .unwrap();
        let opts = SyncOptions::default();
        let zip = export_sync_data(&db, &a.0, &opts).unwrap();
        let db2 = b.db();
        import_sync_data(&db2, &zip, &opts).unwrap();
        verify_search(&db2);
        assert_eq!(
            SettingsRepository::new(&db2)
                .get("fixture-sync")
                .unwrap()
                .as_deref(),
            Some("yes")
        );
        let archive = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
        assert!(
            !archive
                .file_names()
                .map(|name| name.unwrap())
                .any(|s| s.contains("dpapi") || s.contains("clipboard.db"))
        );
    }
}
