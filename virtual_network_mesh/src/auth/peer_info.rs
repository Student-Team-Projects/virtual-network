//! What peers tell each other about themselves, and how it is encoded.

use std::net::Ipv4Addr;

use anyhow::{Context, bail, ensure};

/// The longest node name, in bytes.
pub(super) const MAX_NAME_LEN: usize = 255;

/// What a node tells the peer about itself during authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerInfo {
    pub name: String,
    pub virtual_ipv4: Ipv4Addr,
}

impl PeerInfo {
    /// The longest encoding of any valid peer info.
    pub(super) const MAX_ENCODED_LEN: usize = 4 + MAX_NAME_LEN;

    /// Encodes the info as the virtual IPv4 address followed by the UTF-8 name.
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(4 + self.name.len());
        bytes.extend_from_slice(&self.virtual_ipv4.octets());
        bytes.extend_from_slice(self.name.as_bytes());
        bytes
    }

    pub(super) fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        let Some((virtual_ipv4, name)) = bytes.split_first_chunk::<4>() else {
            bail!("peer info is too short");
        };
        ensure!(name.len() <= MAX_NAME_LEN, "peer name is longer than {MAX_NAME_LEN} bytes");
        let name = std::str::from_utf8(name).context("peer name is not valid UTF-8")?;

        Ok(PeerInfo { name: name.to_owned(), virtual_ipv4: Ipv4Addr::from(*virtual_ipv4) })
    }
}
