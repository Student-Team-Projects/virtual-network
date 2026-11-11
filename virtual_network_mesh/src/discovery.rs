pub struct PeerDiscovery {
    network_key: Vec<u8>,
}

impl PeerDiscovery {
    pub fn new(secret: &str) -> Self {
        let network_key = secret.as_bytes().to_vec();
        Self { network_key }
    }
}
