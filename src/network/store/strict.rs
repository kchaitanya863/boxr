use super::{NetworkRecord, NetworkStore, NetworkStoreData};
use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

impl NetworkStore {
    pub(crate) fn primary_with_home_checked(home: &Path) -> Result<Self> {
        let store = Self {
            index_file: home.join("networks.json"),
        };
        store.load_primary_checked()?;
        Ok(store)
    }

    pub(super) fn load_primary_checked(&self) -> Result<NetworkStoreData> {
        match fs::read(&self.index_file) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("parsing primary network index"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(NetworkStoreData::default())
            }
            Err(error) => Err(error).context("reading primary network index"),
        }
    }

    pub(crate) fn list_primary_checked(&self) -> Result<Vec<NetworkRecord>> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            Ok(self.load_primary_checked()?.networks)
        })
    }

    pub(crate) fn disconnect_primary_checked(&self, id: &str) -> Result<()> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_primary_checked()?;
            let mut changed = false;
            for network in &mut data.networks {
                changed |= network.containers.remove(id).is_some();
            }
            if changed {
                self.save_unlocked(&data)?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_network_teardown_rejects_corruption() {
        let home = tempfile::tempdir().unwrap();
        let store = NetworkStore::primary_with_home_checked(home.path()).unwrap();
        fs::write(home.path().join("networks.json"), b"broken").unwrap();
        assert!(store.list_primary_checked().is_err());
        assert!(store.disconnect_primary_checked("test").is_err());
        assert_eq!(fs::read(&store.index_file).unwrap(), b"broken");
        assert!(NetworkStore::primary_with_home_checked(home.path()).is_err());
    }

    #[test]
    fn primary_network_teardown_is_exact_and_idempotent() {
        let home = tempfile::tempdir().unwrap();
        let native = NetworkStore::with_home(home.path().to_path_buf());
        native
            .connect_container("podman", "test-one", "one")
            .unwrap();
        native
            .connect_container("podman", "test-two", "two")
            .unwrap();
        let store = NetworkStore::primary_with_home_checked(home.path()).unwrap();
        store.disconnect_primary_checked("test-one").unwrap();
        store.disconnect_primary_checked("test-one").unwrap();
        let network = store
            .list_primary_checked()
            .unwrap()
            .into_iter()
            .find(|network| network.name == "podman")
            .unwrap();
        assert!(!network.containers.contains_key("test-one"));
        assert!(network.containers.contains_key("test-two"));
    }
}
