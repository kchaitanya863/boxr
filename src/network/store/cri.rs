use super::{NetworkRecord, NetworkStore, NetworkSubnetSpec};
use crate::network::cidr::subnets_overlap;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;

impl NetworkStore {
    pub(crate) fn prepare_cri_network(&self, subnet: &str, gateway: &str) -> Result<String> {
        let digest = hex::encode(Sha256::digest(subnet.as_bytes()));
        let name = format!("boxr-cri-{}", &digest[..12]);
        let dns_address = format!("{}/32", crate::network::usernet::DEFAULT_DNS_IP);
        for reserved in ["10.88.0.0/16", "172.28.0.0/16", &dns_address] {
            if subnets_overlap(reserved, subnet)? {
                bail!("CRI subnet overlaps reserved network {reserved}");
            }
        }
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_primary_checked()?;
            if let Some(network) = data.networks.iter().find(|network| network.name == name) {
                if network.labels.get("io.boxr.cri").map(String::as_str) != Some("true")
                    || network.subnet != subnet
                    || network.gateway != gateway
                    || network.effective_subnets() != vec![(subnet.into(), gateway.into())]
                    || network.driver != "bridge"
                {
                    bail!("CRI network name is occupied by a different network");
                }
            }
            for network in &data.networks {
                if network.name == name {
                    continue;
                }
                for (other, _) in network.effective_subnets() {
                    if subnets_overlap(&other, subnet)? {
                        bail!("CRI subnet overlaps existing network {}", network.name);
                    }
                }
                if data.networks.iter().any(|network| network.name == name) {
                    return Ok(name.clone());
                }
            }
            data.networks.push(NetworkRecord {
                id: digest.clone(),
                name: name.clone(),
                driver: "bridge".into(),
                subnet: subnet.into(),
                gateway: gateway.into(),
                internal: false,
                attachable: false,
                enable_ipv6: false,
                last_allocated_ip: None,
                labels: HashMap::from([("io.boxr.cri".into(), "true".into())]),
                dns_servers: Vec::new(),
                disable_dns: true,
                ipam_driver: String::new(),
                network_interface: format!("bcr{}", &digest[..11]),
                options: HashMap::new(),
                ipam_options: HashMap::from([("driver".into(), "host-local".into())]),
                subnets: vec![NetworkSubnetSpec {
                    subnet: subnet.into(),
                    gateway: gateway.into(),
                    lease_range: None,
                }],
                routes: Vec::new(),
                dns_enabled: false,
                created_at: chrono::Utc::now(),
                containers: HashMap::new(),
            });
            let parent = self
                .index_file
                .parent()
                .context("missing network index directory")?;
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            file.write_all(&serde_json::to_vec_pretty(&data)?)?;
            file.as_file().sync_all()?;
            file.persist(&self.index_file)
                .map_err(|error| error.error)?;
            File::open(parent)?.sync_all()?;
            Ok(name.clone())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cri_network_creation_is_checked_idempotent_and_preserves_existing_networks() {
        let home = tempfile::tempdir().unwrap();
        let native = NetworkStore::with_home(home.path().to_path_buf());
        let store = NetworkStore::primary_with_home_checked(home.path()).unwrap();
        let before = native.list().len();
        let name = store
            .prepare_cri_network("10.99.0.0/16", "10.99.0.1")
            .unwrap();
        assert_eq!(
            store
                .prepare_cri_network("10.99.0.0/16", "10.99.0.1")
                .unwrap(),
            name
        );
        assert_eq!(store.list_primary_checked().unwrap().len(), before + 1);
        assert!(
            store
                .prepare_cri_network("10.88.0.0/17", "10.88.0.1")
                .is_err()
        );
        assert!(
            store
                .prepare_cri_network("10.0.2.0/24", "10.0.2.1")
                .is_err()
        );
        std::fs::write(home.path().join("networks.json"), b"broken").unwrap();
        assert!(
            store
                .prepare_cri_network("10.100.0.0/16", "10.100.0.1")
                .is_err()
        );
        assert_eq!(
            std::fs::read(home.path().join("networks.json")).unwrap(),
            b"broken"
        );
    }
}
