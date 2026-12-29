//! Password-protected, bounded-memory sidecar for local portable backups.
//! WebDAV does not use this format.
use super::sanitize_zip_relative_path;
use crate::database::vault::{self, Scratch};
use rusqlite::{Connection, OpenFlags, params};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const ROOTS: [&str; 3] = ["images", "icons", "staged"];
const INVALID: &str = "附件备份不完整、密码不符或路径无效";
const CHUNK: usize = 256 * 1024;
type Outcome<T> = Result<T, String>;

fn checked<T, E>(value: Result<T, E>) -> Outcome<T> {
    value.map_err(|_| INVALID.to_owned())
}

fn check_node(path: &Path) -> Outcome<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(INVALID.into()),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(INVALID.into());
        }
    }
    if meta.is_symlink() || !(meta.is_dir() || meta.is_file()) {
        return Err(INVALID.into());
    }
    Ok(())
}

pub(super) fn destination(root: &Path, name: &str) -> Outcome<PathBuf> {
    let rel = sanitize_zip_relative_path(name).ok_or(INVALID)?;
    if !ROOTS.iter().any(|r| rel.starts_with(r))
        || rel.components().count() < 2
        || name.contains([':', '\\', '\0'])
    {
        return Err(INVALID.into());
    }
    let mut dest = root.to_owned();
    for part in rel.components() {
        let component = part.as_os_str().to_str().ok_or(INVALID)?;
        if component.ends_with(['.', ' ']) {
            return Err(INVALID.into());
        }
        dest.push(component);
        check_node(&dest)?;
    }
    Ok(dest)
}

fn collect(c: &Connection, root: &Path, dir: &Path) -> Outcome<()> {
    check_node(dir)?;
    if !checked(dir.try_exists())? {
        return Ok(());
    }
    for item in checked(fs::read_dir(dir))? {
        let path = checked(item)?.path();
        check_node(&path)?;
        if path.is_dir() {
            collect(c, root, &path)?;
            continue;
        }
        let name = checked(path.strip_prefix(root))?
            .to_str()
            .ok_or(INVALID)?
            .replace('\\', "/");
        if destination(root, &name)? != path {
            return Err(INVALID.into());
        }
        let mut file = checked(File::open(&path))?;
        let size = checked(file.metadata())?.len();
        checked(c.execute(
            "INSERT INTO files(name,size) VALUES(?1,?2)",
            params![name, checked(i64::try_from(size))?],
        ))?;
        let id = c.last_insert_rowid();
        let mut buf = zeroize::Zeroizing::new(vec![0; CHUNK]);
        let mut total = 0;
        loop {
            let n = checked(file.read(&mut buf))?;
            if n == 0 {
                break;
            }
            checked(c.execute(
                "INSERT INTO chunks(file,bytes) VALUES(?1,?2)",
                params![id, &buf[..n]],
            ))?;
            total += n as u64;
        }
        if total != size {
            return Err("附件正在变化，请稍后重试".into());
        }
    }
    Ok(())
}

pub(super) fn package(root: &Path, key: &str, digest: &[u8]) -> Outcome<Scratch> {
    let scratch = Scratch(vault::temp(&root.join("media")));
    let mut c = vault::open(
        &scratch.0,
        key,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    checked(c.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA journal_mode=DELETE;"))?;
    let tx = checked(c.transaction())?;
    checked(tx.execute_batch(
        "CREATE TABLE binding(hash BLOB);
        CREATE TABLE files(id INTEGER PRIMARY KEY, name TEXT UNIQUE, size INTEGER);
        CREATE TABLE chunks(seq INTEGER PRIMARY KEY, file INTEGER, bytes BLOB);
        CREATE INDEX file_order ON chunks(file,seq);",
    ))?;
    checked(tx.execute("INSERT INTO binding VALUES(?1)", [digest]))?;
    for dir in ROOTS {
        collect(&tx, root, &root.join(dir))?;
    }
    checked(tx.commit())?;
    vault::integrity(&c, true)?;
    Ok(scratch)
}

/// Windows refuses to replace a read-only destination. Restore the flag even on failure.
pub(super) fn publish(source: &Path, dest: &Path) -> Outcome<()> {
    check_node(dest)?;
    #[cfg(windows)]
    if let Ok(meta) = fs::symlink_metadata(dest)
        && meta.is_file()
        && meta.permissions().readonly()
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let file = checked(File::open(dest))?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file owns the live handle, and info is writable for the duration of the call.
        checked(unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) })?;
        if info.nNumberOfLinks != 1 {
            return Err("无法覆盖带硬链接的只读附件".into());
        }
        let writable = checked(fs::metadata(source))?.permissions();
        if writable.readonly() {
            return Err(INVALID.into());
        }
        checked(fs::set_permissions(dest, writable))?;
        let result = fs::rename(source, dest);
        checked(fs::set_permissions(dest, meta.permissions()))?;
        return checked(result);
    }
    checked(fs::rename(source, dest))
}

pub(super) fn restore(root: &Path, key: &str, digest: &[u8], mut input: impl Read) -> Outcome<u32> {
    let scratch = Scratch(vault::temp(&root.join("media")));
    let mut output = checked(File::create_new(&scratch.0))?;
    checked(std::io::copy(&mut input, &mut output))?;
    drop(output);
    let c = vault::open(&scratch.0, key, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    checked(c.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;"))?;
    vault::integrity(&c, true)?;
    let binding: Vec<u8> = checked(c.query_row("SELECT hash FROM binding", [], |row| row.get(0)))?;
    if binding != digest {
        return Err(INVALID.into());
    }
    let mut query = checked(c.prepare("SELECT id,name,size FROM files ORDER BY id"))?;
    let mut rows = checked(query.query([]))?;
    let mut chunks = checked(c.prepare("SELECT bytes FROM chunks WHERE file=?1 ORDER BY seq"))?;
    let mut prepared = Vec::new();
    // Validate and stage every file before replacing any existing attachment.
    while let Some(row) = checked(rows.next())? {
        let id: i64 = checked(row.get(0))?;
        let name: String = checked(row.get(1))?;
        let size = checked(u64::try_from(checked(row.get::<_, i64>(2))?))?;
        let dest = destination(root, &name)?;
        checked(fs::create_dir_all(dest.parent().ok_or(INVALID)?))?;
        let staged = Scratch(vault::temp(&dest));
        let mut file = checked(File::create_new(&staged.0))?;
        let mut data = checked(chunks.query([id]))?;
        while let Some(chunk) = checked(data.next())? {
            let blob = checked(chunk.get_ref(0))?;
            checked(file.write_all(checked(blob.as_blob())?))?;
        }
        if checked(file.metadata())?.len() != size {
            return Err(INVALID.into());
        }
        prepared.push((staged, dest));
    }
    let count = checked(prepared.len().try_into())?;
    for (staged, dest) in prepared {
        publish(&staged.0, &dest)?
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portable_media_roundtrip_and_mismatches() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let target = root.join("new");
        let name = "staged/session/带空格 file.txt";
        fs::create_dir_all(root.join("staged/session")).unwrap();
        fs::create_dir_all(root.join("icons")).unwrap();
        fs::create_dir_all(&target).unwrap();
        let data = b"only-private-fixture".repeat(20000);
        fs::write(root.join(name), &data).unwrap();
        fs::write(root.join("icons/empty"), []).unwrap();
        fs::create_dir_all(root.join("images")).unwrap();
        let sample = image::RgbaImage::from_pixel(120, 80, image::Rgba([7, 9, 40, 255]));
        sample.save(root.join("images/sample.png")).unwrap();
        let key = vault::portable("fixture-only-1234").unwrap();
        let media = package(&root, &key, b"database").unwrap();
        let buf = fs::read(&media.0).unwrap();
        for marker in [
            b"only-private-fixture".as_slice(),
            name.as_bytes(),
            b"SQLite format 3",
        ] {
            assert!(!buf.windows(marker.len()).any(|w| w == marker));
        }
        assert!(restore(&target, "wrong", b"database", buf.as_slice()).is_err());
        assert!(restore(&target, &key, b"other", buf.as_slice()).is_err());
        assert!(restore(&target, &key, b"database", &buf[..buf.len() / 2]).is_err());
        assert!(!target.join(name).exists());
        assert_eq!(
            restore(&target, &key, b"database", buf.as_slice()).unwrap(),
            3
        );
        assert_eq!(
            image::open(target.join("images/sample.png"))
                .unwrap()
                .into_rgba8(),
            sample
        );
        assert_eq!(fs::read(target.join(name)).unwrap(), data);
        assert_eq!(fs::metadata(target.join("icons/empty")).unwrap().len(), 0);
        drop(media);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn readonly_restore_keeps_flag_on_success_and_failure() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        let dest = root.join("old");
        let tmp = root.join("new");
        let alias = root.join("alias");
        fs::write(&dest, b"old").unwrap();
        let original = fs::metadata(&dest).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&dest, readonly).unwrap();
        assert!(publish(&tmp, &dest).is_err());
        assert!(fs::metadata(&dest).unwrap().permissions().readonly());
        fs::write(&tmp, b"new").unwrap();
        fs::hard_link(&dest, &alias).unwrap();
        assert!(publish(&tmp, &dest).is_err());
        assert_eq!(fs::read(&alias).unwrap(), b"old");
        assert!(fs::metadata(&alias).unwrap().permissions().readonly());
        fs::set_permissions(&alias, original.clone()).unwrap();
        fs::remove_file(alias).unwrap();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&dest, readonly).unwrap();
        publish(&tmp, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        assert!(fs::metadata(&dest).unwrap().permissions().readonly());
        fs::set_permissions(&dest, original).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reject_escapes_and_unrelated_files() {
        for name in [
            "images/../clipboard.db",
            "clipboard.db.dpapi",
            "images/a:bad",
            "icons/",
            "staged/a/../../evil",
            "/images/example",
            "images/bad.",
        ] {
            assert!(destination(Path::new("."), name).is_err());
        }
    }
}
