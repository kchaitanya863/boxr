use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAGIC: &[u8; 8] = b"BOXRCRI1";
const HEADER_SIZE: usize = MAGIC.len() + 8 + 32;
const SLOTS: [&str; 2] = ["state.0", "state.1"];

pub(super) struct Journal {
    directory: PathBuf,
    state: Mutex<JournalState>,
}

struct JournalState {
    slots: [File; 2],
    current: Option<Snapshot>,
}

struct Snapshot {
    sequence: u64,
    data: Vec<u8>,
}

fn checksum(sequence: [u8; 8], data: &[u8]) -> [u8; 32] {
    let mut sha = Sha256::new();
    sha.update(MAGIC);
    sha.update(sequence);
    sha.update(data);
    sha.finalize().into()
}

fn decode(slot: usize, bytes: Vec<u8>) -> Option<Snapshot> {
    let header = bytes.get(..HEADER_SIZE)?;
    if &header[..8] != MAGIC {
        return None;
    }
    let seq: [u8; 8] = header[8..16].try_into().ok()?;
    let sequence = u64::from_le_bytes(seq);
    let data = &bytes[HEADER_SIZE..];
    if sequence == 0 || (sequence - 1) % 2 != slot as u64 || checksum(seq, data) != header[16..] {
        return None;
    }
    Some(Snapshot {
        sequence,
        data: data.to_vec(),
    })
}

impl Journal {
    pub(super) fn open(directory: &Path) -> Result<(Self, Option<Vec<u8>>)> {
        let paths = SLOTS.map(|name| directory.join(name));
        let open = |path: &Path| -> Result<File> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o600)
                .open(path)
                .with_context(|| format!("opening {}", path.display()))?;
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.nlink() != 1 {
                bail!("invalid CRI state slot {}", path.display());
            }
            Ok(file)
        };
        let mut slots = [open(&paths[0])?, open(&paths[1])?];
        let mut current: Option<Snapshot> = None;
        let mut nonempty = false;
        for (index, file) in slots.iter_mut().enumerate() {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .with_context(|| format!("reading {}", paths[index].display()))?;
            nonempty |= !bytes.is_empty();
            if let Some(snapshot) = decode(index, bytes)
                && current
                    .as_ref()
                    .is_none_or(|head| head.sequence < snapshot.sequence)
            {
                current = Some(snapshot);
            }
        }
        if nonempty && current.is_none() {
            bail!("no valid persisted CRI state snapshot");
        }
        // Persist both filenames before accepting transactions. A commit never changes the directory.
        File::open(directory)?.sync_all()?;
        let data = current.as_ref().map(|snapshot| snapshot.data.clone());
        Ok((
            Self {
                directory: directory.to_owned(),
                state: Mutex::new(JournalState { slots, current }),
            },
            data,
        ))
    }

    pub(super) fn commit(&self, data: &[u8]) -> Result<bool> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("CRI state journal lock poisoned"))?;
        if state
            .current
            .as_ref()
            .is_some_and(|snapshot| snapshot.data == data)
        {
            return Ok(false);
        }
        let sequence = state
            .current
            .as_ref()
            .map_or(0, |snapshot| snapshot.sequence)
            .checked_add(1)
            .context("CRI state journal sequence exhausted")?;
        let slot = ((sequence - 1) % 2) as usize;
        let mut header = [0; HEADER_SIZE];
        header[..8].copy_from_slice(MAGIC);
        header[8..16].copy_from_slice(&sequence.to_le_bytes());
        header[16..].copy_from_slice(&checksum(sequence.to_le_bytes(), data));
        let write_snapshot = |file: &File| -> Result<()> {
            file.write_all_at(&header, 0)?;
            file.write_all_at(data, HEADER_SIZE as u64)?;
            file.set_len((HEADER_SIZE + data.len()) as u64)?;
            file.sync_data().context("committing CRI state snapshot")
        };
        if state.current.is_none() {
            // Until the first commit there is no previous slot to recover from.
            let file = tempfile::NamedTempFile::new_in(&self.directory)?;
            write_snapshot(file.as_file())?;
            state.slots[slot] = file
                .persist(self.directory.join(SLOTS[slot]))
                .map_err(|error| error.error)
                .context("publishing initial CRI state snapshot")?;
            File::open(&self.directory)?.sync_all()?;
        } else {
            // The current slot is never overwritten until a successor has been synced.
            write_snapshot(&state.slots[slot])?;
        }
        state.current = Some(Snapshot {
            sequence,
            data: data.to_vec(),
        });
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_slot_overwrite_recovers_previous_commit() {
        let dir = tempfile::tempdir().unwrap();
        let (journal, _) = Journal::open(dir.path()).unwrap();
        assert!(journal.commit(b"intent").unwrap());
        assert!(journal.commit(b"running").unwrap());
        assert!(!journal.commit(b"running").unwrap());
        {
            let state = journal.state.lock().unwrap();
            state.slots[0].write_all_at(&3u64.to_le_bytes(), 8).unwrap();
            state.slots[0].sync_data().unwrap();
        }
        drop(journal);
        let (reopened, data) = Journal::open(dir.path()).unwrap();
        assert_eq!(data.as_deref(), Some(b"running".as_slice()));
        assert!(reopened.commit(b"stopped").unwrap());
        drop(reopened);
        let (_, data) = Journal::open(dir.path()).unwrap();
        assert_eq!(data.as_deref(), Some(b"stopped".as_slice()));
    }
}
