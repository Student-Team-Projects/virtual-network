# [RFC #0004]: Network secret and peer authentication

Status: **Draft**

## Abstract

This document specifies how peers of a virtual network prove membership to each other using a single PSK (pre-shared key), how that shared secret is represented, and the restrictions on information withheld from peers that have not yet proven membership. The following document lists several possibilities of achieving the desired goals.

## Introduction

[RFC #0002] proposes using the public Amino DHT for peer discovery with a static, well-known CID per virtual network. One of the consequences of this, however, is that anyone who knows the CID would be able to enumerate all peers or spam provider records. The method of authenticating a remote peer that is about to join is not defined either.
This RFC answers those questions under the following goals:

- **G1**: There are no privileged nodes. Every member has the same rights and the same knowledge ([RFC #0001]: avoid single points of failure).
- **G2**: An outsider must not learn the IP address of a connected peer until it proves that it is allowed to join.
- **G3**: Everything works over public infrastructure (Amino DHT, public Circuit Relay v2 servers) without an always-online node owned by the network ([RFC #0001], [RFC #0002]).
- **G4**: Operation is simple: one secret to hand out and nothing to renew.

Non-goals: hiding IPs from other members, per-peer revocation, hiding IPs from relay servers and DHT nodes.

## Terminology

- **Network secret** (`S`): a 256-bit random key shared by all members of one virtual network.
- **Member**: a peer that knows `S`.
- **Outsider**: any party that does not know `S`. This includes relay servers and DHT nodes.
- **Unconfirmed connection**: a connection on which the `/vnet/auth` protocol has not (yet) succeeded.
- **Confirmed connection**: a connection on which both sides have proven knowledge of `S`.
- **Connection address**: as defined in [RFC #0002].

## Threat model

Adversaries considered:

- An outsider that learns a member's Peer ID and relay address (the address is published in DHT records and anyone can dial it) and dials the member hoping to learn its IP address.
- An outsider that scans or spams the DHT for providers of the virtual network.
- An active attacker that impersonates the network using fabricated provider records.
- A malicious relay operator. It sees the IP of every peer that holds a reservation with it and can drop or delay connections, but it cannot read or modify the traffic, because Noise runs end to end through the circuit.
- A malicious DHT node. It sees the IP of every peer that publishes or queries records through it.

Out of scope: a member that leaks or abuses `S` (handled only by rotation) and global passive adversaries performing traffic analysis.

## The network secret

- `S` MUST be 256 bits from a cryptographically secure random number generator. It MUST NOT be a human-chosen passphrase.
- `S` is created by whoever creates the network, and is handed to new members out of band (a file, a QR code, a message through a channel the members already trust). The textual encoding should carry a checksum and possibly a version prefix to catch typing and copy errors.
- Implementations SHOULD store `S` in a file readable only by the service user (or in the systemd credential store), keep it in memory only as long as needed, zeroize derived keys on drop, and never log it.
- All members are equal. Whoever holds `S` can admit others by handing it over. This is intended by G1.

## Key derivation

`S` is never used directly. All keys are derived with HKDF-SHA256 (RFC 5869). Labels are ASCII byte strings.

```
PRK    = HKDF-Extract(salt = vnet/v1, IKM = S)
K_disc = HKDF-Expand(PRK, info = vnet/v1/discovery, L = 32)
K_auth = HKDF-Expand(PRK, info = vnet/v1/auth,      L = 32)
```

### Why two keys

- **Different exposure.** Values derived from `K_disc` (the DHT lookup keys) are visible to every DHT node storing or serving the records. `K_auth` only ever produces MACs sent over the encrypted channel to a peer. A bug or leak in one use must not weaken the other.
- **A leak of one does not reveal the other.** HKDF is one-way, so someone who learns the CID for a given day, or even `K_disc`, still cannot forge an authentication MAC.
- **No cross-protocol confusion.** Using one key for both a hash of an attacker-influenced value (the epoch) and for MACs invites constructions where output from one context is valid in the other. Separate keys plus separate labels rule this out by construction.
- **Independent evolution.** The discovery scheme can change (epoch length, record format) and new keys can be added with new labels, without touching the authentication protocol or existing keys.

The cost is two HKDF calls at startup. Known-answer test vectors for all derivations MUST be published with the implementation.

## Discovery

This section replaces the static `cid` of [RFC #0002] with one derived from `K_disc`.

```
epoch     = floor(unix_time_seconds / 86400)       (UTC)
seed      = HKDF-Expand(K_disc, info = vnet/v1/epoch || u64_be(epoch), L = 32)
cid(epoch) = CIDv1(raw, sha2-256(seed))
```

- **Publishing.** A connected peer publishes a provider record for `cid(epoch)` containing only its relay circuit multiaddress, as in [RFC #0002]. It republishes according to the Amino provider-record expiry and republish intervals.
- **Querying.** A joining peer queries `cid(epoch - 1)`, `cid(epoch)` and `cid(epoch + 1)` to tolerate clock skew, in parallel with dialing cached peers.
- **Effect.** Outsiders cannot compute the lookup key, so they cannot enumerate peers or spam the records. Provider records for old epochs expire on their own. A leaked CID exposes the network for roughly one day and gives no access to `S`.
- **Residual exposure.** The DHT nodes responsible for `cid(epoch)` see who publishes and who queries it, including their IPs. See Security considerations.

## Authentication protocol

Protocol ID: `/vnet/auth/1.0.0`. It runs on a substream of a connection that has already completed the libp2p Noise handshake, directly or through a Circuit Relay v2 circuit. Noise authenticates both Peer IDs end to end, so a relay cannot forge or replay them.

**Roles.** The peer that opens the `/vnet/auth` substream is the initiator (I) and the other is the responder (R). In the case where the initiator is not well-defined, the peer with the smaller Peer ID is the initiator.

**Messages.**

```
1. R -> I : n_R                                  32 random bytes
2. I -> R : n_I || MAC_I                         n_I: 32 random bytes
3. R -> I : MAC_R                                sent only if MAC_I verified

MAC_I = HMAC-SHA256(K_auth, vnet/v1/auth/init || len(PID_I) || PID_I || len(PID_R) || PID_R || n_R || n_I)
MAC_R = HMAC-SHA256(K_auth, vnet/v1/auth/resp || len(PID_R) || PID_R || len(PID_I) || PID_I || n_I || n_R)
```

Peer IDs are encoded in their canonical binary form with a 2-byte big-endian length prefix.

**Rules.**

- The responder MUST verify `MAC_I` (constant-time comparison) before sending anything that depends on `S`. If it fails, the responder closes the substream without an error message.
- The initiator MUST verify `MAC_R` and close the connection if it fails. This is what protects a joiner against fabricated provider records.
- The whole exchange has a short timeout (suggested: 5 seconds).
- On success, both sides mark the connection as confirmed.
- A confirmed state belongs to the connection. A new connection to the same Peer ID, for example a direct connection after hole punching, authenticates again.
- During a secret rotation (below) a peer may hold two secrets. The initiator then sends one MAC per active secret and the responder tries each of its own. No key identifier is sent on the wire, because a stable identifier would let outsiders link different Peer IDs to the same network.

**Properties.**

- Mutual proof of knowledge of `S`.
- Fresh nonces from both sides plus role labels and both Peer IDs inside the MAC prevent replay, reflection and relaying between sessions.
- An outsider that dials a member receives only a random nonce and learns nothing about `S`.
- A fake responder that obtains `MAC_I` over a nonce it chose can only test guesses of `S` offline, which is infeasible for a 256-bit random secret. This is why `S` must have full entropy.

## Gating of protocols for unconfirmed peers

The default for an unconfirmed connection is deny. Only multistream negotiation, the Noise session itself and `/vnet/auth` are available.

| Protocol | Unconfirmed | Confirmed | Reason |
| --- | --- | --- | --- |
| `/vnet/auth` | yes | yes | needed to confirm |
| identify | **no** | yes | no revealing addresses to unconfirmed  |
| Hole punching | **no** | yes | exchanges direct addresses and causes direct connections |
| Peer list | **no** | yes | hands out addresses of other members |
| ping | **no** | yes | needless fingerprinting surface |
| VPN data | **no** | yes | members only |

Address handling:

- A peer keeps two address sets: a **public set** that contains only its relay circuit addresses, and a **member set** with direct addresses. Only the public set may be given to unconfirmed peers or published in DHT records. Direct addresses go into the member set only.
- Addresses are shared from the member set only after confirmation.

## Rotation and ejection

There is no per-peer revocation and the removal of members is likely to be out of scope. A member can be removed only by changing `S`.

1. Generate `S'` and hand it out to the members who stay, out of band.
2. For an overlap window (suggested: 7 days) every peer accepts handshakes under either secret, sends one MAC per secret, and publishes and queries discovery records under both.
3. When the window ends, the old secret is deleted. Connections confirmed with it are re-authenticated or closed. Peers that were offline for longer than the window must be given the new secret again.

Ejecting a peer requires an out-of-band channel that excludes it. Handing out `S'` over the network would also reach the peer being removed.

A local deny-list of Peer IDs can be used as a temporary option before rotation. It is not a security measure, unless an ejected holder of `S` cannot generate a new Peer ID.

A significant drawback regarding the use of rotation relates to [RFC #0001] - *"Peers might be offline for extended periods of time"*. Should such a peer be offline past the allowed overlap window, they will be excluded from the network.

## Alternatives considered

### A. Application-layer PSK gating (this proposal)

- **pro**: Works over the public Amino DHT and public relays (G3).
- **pro**: One secret, trivial onboarding, no privileged nodes (G1, G4).
- **pro**: Outsiders can neither find the network nor extract anything from a dial.
- **pro**: Small attack surface: one HMAC exchange.
- **con**: No per-peer revocation. One leaked secret compromises the whole network.
- **con**: Members see each other's IPs.
- **con**: Relays and DHT nodes still see IPs of peers connected to them.
- **con**: Discovery depends on loosely synchronized clocks.
- **con**: Gating identify and DCUtR needs custom handler code.

### B. libp2p private networks (transport-level PSK)

The pnet mechanism encrypts the whole connection with a stream cipher keyed from the PSK, before Noise.

- **pro**: Outsiders cannot complete even a transport handshake, so not even supported protocols are exposed.
- **pro**: No per-protocol gating is needed.
- **con**: Every hop must know the PSK, so public relays and the public Amino DHT cannot be used. This breaks G3 and requires own relays and DHT.
- **con**: No rotation or key separation support.

### C. Signed membership certificates

A root key (optionally with delegated issuers) signs a certificate for each Peer ID.

- **pro**: Per-peer revocation, expiry and attribution.
- **pro**: A compromised member does not compromise the network.
- **con**: Requires privileged key holders, which violates G1.
- **con**: Expiry needs renewal.
- **con**: Joining needs an interaction with an issuer, who does not need be available.

### D. Static Peer ID allow-list

Each member lists the Peer IDs it accepts and drops all other connections before any protocol runs.

- **pro**: No shared secret, per-peer removal, no privileged nodes.
- **pro**: Trivial trust logic.
- **con**: Admitting a member means editing every member's configuration (n by n), with no automatic propagation.
- **con**: Discovery still needs a way to find allowed peers, for example by Peer ID, which is public and enumerable.
- **note**: Could be layered on top of the PSK for stricter groups.

### E. Discovery key variants

1. **Static CID.**
   - **pro**: Simplest, needs no clocks.
   - **con**: Anyone who learns the CID can enumerate peers, permanently.
2. **Epoch-derived CID (proposed).**
   - **pro**: Outsiders cannot compute it, and exposure from leaks is limited to one epoch.
   - **con**: Clock dependency, three queries per discovery round.

## Security considerations

| Threat | Mitigation |
| --- | --- |
| Outsider enumerates peers through the DHT | Epoch-derived `cid(epoch)`; the key cannot be computed without `S` |
| Outsider dials a peer to learn its IP | Only Noise and `/vnet/auth` are served; only relay addresses are exposed |
| Fabricated provider records | Initiator verifies `MAC_R`; no data is trusted before that |
| Replay or reflection of a handshake | Fresh nonces, role labels, Peer IDs bound into the MAC |
| Man in the middle on the relay | Noise end to end; Peer IDs bound into the MAC |
| Offline guessing of `S` | 256-bit random `S` |
| Pre-auth resource exhaustion | Limits on concurrent unconfirmed connections, per source and per relay, short timeout |
| Leaked `S` or malicious member | **Not covered**; rotation only |
| Relay and DHT nodes seeing IPs | **Not covered** |

Known limitations:

- **Relay servers and DHT nodes see peer IPs.** They are outsiders by definition, but they cannot be avoided without an anonymizing transport or member-run infrastructure. A DHT node responsible for `cid(epoch)` can additionally link IPs to the network.
- **Members see each other's IPs** after confirmation.
- **Protocol support is observable.** An outsider that can dial a Peer ID can learn that it speaks `/vnet/auth/1.0.0`, and therefore that it is probably a member of some virtual network. It cannot tell which network, and learns no IP.
- **Members are not trusted for correctness.** A member can send false peer lists. Authentication proves membership, not honesty.
- **Clock dependence.** A peer with a badly wrong clock fails to find others. NTP is assumed.

## Open questions

- Epoch length: 24 hours, or shorter to limit exposure of a leaked CID.
- Which rust-libp2p mechanism to use for gating identify and DCUtR (needs a prototype).
- Textual encoding of `S` and the contents of the join bundle (secret, optional bootstrap hints).
- The specifics (and scope, if any) of implementing the secret rotation and - if we temporarily allow multiple secrets simultaneously - the extension of the authentication protocol to accommodate that.
- Whether a confirmed Peer ID may be cached across connections.

## References

[RFC #0001]: ./0001-design-goals.md
[RFC #0002]: ./0002-global-peer-discovery.md
[RFC #0003]: ./0003-architecture.md
- HKDF: https://www.rfc-editor.org/rfc/rfc5869
