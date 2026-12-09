use anyhow::{Context, Result, bail};
use flate2::read::MultiGzDecoder;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path};
use tar::Archive;

pub(super) fn apply(layer_path: &Path, root: &Path) -> Result<()> {
    let mut probe = File::open(layer_path)?;
    let mut header = [0; 2];
    let count = probe.read(&mut header)?;
    let file = File::open(layer_path)?;
    let reader: Box<dyn Read> = if count == 2 && header == [0x1f, 0x8b] {
        Box::new(MultiGzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = Archive::new(reader);
    let canonical_root = root.canonicalize()?;
    for item in archive.entries()? {
        let entry = item?;
        let path = entry.path()?;
        if path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            bail!("invalid layer path: {:?}", path);
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(target) = name.strip_prefix(".wh.") else {
            continue;
        };
        if name != ".wh..wh..opq"
            && (target.is_empty() || target.contains("..") || target.contains('\\'))
        {
            bail!("invalid whiteout: {:?}", path);
        }
        let parent = root.join(path.parent().unwrap_or(Path::new("")));
        if !parent.exists() {
            continue;
        }
        if !parent.canonicalize()?.starts_with(&canonical_root) {
            bail!("whiteout parent escapes image root: {:?}", path);
        }
        if name == ".wh..wh..opq" {
            for entry in fs::read_dir(&parent)? {
                remove_if_present(&entry?.path())?;
            }
        } else {
            remove_if_present(&parent.join(target))?;
        }
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let result = if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    result.with_context(|| format!("removing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn strict_whiteouts_apply_before_entries_regardless_of_archive_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir/old"), b"old").unwrap();
        fs::write(root.join("replacement"), b"old").unwrap();
        fs::write(root.join("gone"), b"old").unwrap();
        let archive_path = dir.path().join("layer.tar");
        let mut archive = tar::Builder::new(File::create(&archive_path).unwrap());
        for (path, data) in [
            ("dir/new", &b"new"[..]),
            ("replacement", &b"new"[..]),
            ("dir/.wh..wh..opq", &b""[..]),
            (".wh.replacement", &b""[..]),
            (".wh.gone", &b""[..]),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            archive.append_data(&mut header, path, data).unwrap();
        }
        archive.finish().unwrap();
        super::super::unpack_layer_strict(&archive_path, &root).unwrap();
        assert_eq!(fs::read(root.join("dir/new")).unwrap(), b"new");
        assert_eq!(fs::read(root.join("replacement")).unwrap(), b"new");
        assert!(!root.join("dir/old").exists());
        assert!(!root.join("gone").exists());
    }

    #[test]
    fn strict_whiteouts_work_across_gzip_members() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("gone"), b"old").unwrap();
        let mut archive = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o644);
        header.set_cksum();
        archive
            .append_data(&mut header, ".wh.gone", &b""[..])
            .unwrap();
        let tar = archive.into_inner().unwrap();
        let mut gzip = Vec::new();
        for part in [&tar[..256], &tar[256..]] {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(part).unwrap();
            gzip.extend(encoder.finish().unwrap());
        }
        let path = dir.path().join("layer.tar.gz");
        fs::write(&path, gzip).unwrap();
        super::super::unpack_layer_strict(&path, &root).unwrap();
        assert!(!root.join("gone").exists());
    }

    #[cfg(unix)]
    #[test]
    fn strict_extraction_restores_read_only_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let archive_path = dir.path().join("layer.tar");
        let mut archive = tar::Builder::new(File::create(&archive_path).unwrap());
        let mut directory = tar::Header::new_gnu();
        directory.set_entry_type(tar::EntryType::Directory);
        directory.set_size(0);
        directory.set_mode(0o555);
        directory.set_cksum();
        archive
            .append_data(&mut directory, "readonly", &b""[..])
            .unwrap();
        let mut file = tar::Header::new_gnu();
        file.set_size(4);
        file.set_mode(0o644);
        file.set_cksum();
        archive
            .append_data(&mut file, "readonly/file", &b"data"[..])
            .unwrap();
        archive.finish().unwrap();
        super::super::unpack_layer_strict(&archive_path, &root).unwrap();
        assert_eq!(fs::read(root.join("readonly/file")).unwrap(), b"data");
        assert_eq!(
            fs::metadata(root.join("readonly"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
    }
}
