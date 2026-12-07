//! End-to-end encryption keys for Fleetcomms.
//!
//! Every chat room (and the voice room that goes with it) is an MLS group
//! (RFC 9420). Members are devices, each with a credential that names the
//! device and is signed with the device's own Ed25519 key, the same key the
//! org server registered at sign-in. The org server is only the delivery
//! service: it stores key packages, orders commits and hands out welcomes.
//! It never holds group secrets.
//!
//! From each epoch's secret, two keys are exported: one for voice (LiveKit
//! frame encryption) and one for chat (AES-256-GCM over messages and
//! pictures). A member who leaves stops being able to derive the next
//! epoch's keys; a new member gets keys from its join onward.

use anyhow::{Context, Result, anyhow, bail};
use openmls::prelude::tls_codec::{Deserialize as TlsDeserialize, Serialize as TlsSerialize};
use openmls::prelude::*;
use openmls_basic_credential::SignatureKeyPair;
use openmls_memory_storage::MemoryStorage;
use openmls_rust_crypto::RustCrypto;
use openmls_traits::OpenMlsProvider;
use std::collections::HashMap;

pub mod seal;

/// X25519, AES-128-GCM, SHA-256, Ed25519: Ed25519 matches the device keys.
pub const SUITE: Ciphersuite = Ciphersuite::MLS_128_DHKEMX25519_AES128GCM_SHA256_Ed25519;

/// What a key is for; each is exported separately from the epoch secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Voice,
    Chat,
}

impl Purpose {
    fn label(self) -> &'static str {
        match self {
            Purpose::Voice => "fleetcomms voice v1",
            Purpose::Chat => "fleetcomms chat v1",
        }
    }
}

/// Crypto plus a storage that can be saved to and loaded from bytes.
#[derive(Default)]
struct Provider {
    crypto: RustCrypto,
    storage: MemoryStorage,
}

impl OpenMlsProvider for Provider {
    type CryptoProvider = RustCrypto;
    type RandProvider = RustCrypto;
    type StorageProvider = MemoryStorage;

    fn storage(&self) -> &Self::StorageProvider {
        &self.storage
    }
    fn crypto(&self) -> &Self::CryptoProvider {
        &self.crypto
    }
    fn rand(&self) -> &Self::RandProvider {
        &self.crypto
    }
}

/// A commit this device made, waiting for the server to accept it.
#[derive(Debug, Clone)]
pub struct Commit {
    /// The group's epoch before the commit.
    pub epoch: u64,
    pub commit: Vec<u8>,
    /// For the devices added, if any.
    pub welcome: Option<Vec<u8>>,
}

/// One device's MLS state: its signing key, credential and groups.
pub struct Device {
    provider: Provider,
    signer: SignatureKeyPair,
    credential: CredentialWithKey,
    identity: String,
    groups: HashMap<String, MlsGroup>,
}

fn gid(group: &str) -> GroupId {
    GroupId::from_slice(group.as_bytes())
}

fn ser(m: &MlsMessageOut) -> Result<Vec<u8>> {
    m.tls_serialize_detached()
        .map_err(|e| anyhow!("encoding: {e}"))
}

fn message_in(bytes: &[u8]) -> Result<MlsMessageIn> {
    MlsMessageIn::tls_deserialize_exact(bytes).map_err(|e| anyhow!("decoding: {e}"))
}

impl Device {
    /// `identity` names this device (e.g. "<user id>/<key fingerprint>");
    /// `private_key` is the device's Ed25519 key. `state` is what [`save`]
    /// returned last time, if anything.
    ///
    /// [`save`]: Device::save
    pub fn open(identity: &str, private_key: &[u8; 32], state: Option<&[u8]>) -> Result<Self> {
        let provider = Provider::default();
        if let Some(bytes) = state {
            let map: HashMap<String, String> =
                serde_json::from_slice(bytes).context("reading the encryption state")?;
            let mut values = provider.storage.values.write().expect("storage");
            for (k, v) in map {
                values.insert(b64_decode(&k)?, b64_decode(&v)?);
            }
        }
        let public = ed25519_public(private_key);
        let signer = SignatureKeyPair::from_raw(
            SUITE.signature_algorithm(),
            private_key.to_vec(),
            public.to_vec(),
        );
        let credential = CredentialWithKey {
            credential: BasicCredential::new(identity.as_bytes().to_vec()).into(),
            signature_key: public.to_vec().into(),
        };
        let mut device = Device {
            provider,
            signer,
            credential,
            identity: identity.to_string(),
            groups: HashMap::new(),
        };
        device.load_groups()?;
        Ok(device)
    }

    /// Groups in storage come back by id.
    fn load_groups(&mut self) -> Result<()> {
        let ids: Vec<String> = {
            let values = self.provider.storage.values.read().expect("storage");
            values
                .get(INDEX_KEY)
                .map(|b| serde_json::from_slice(b))
                .transpose()?
                .unwrap_or_default()
        };
        for id in ids {
            if let Some(g) = MlsGroup::load(self.provider.storage(), &gid(&id))
                .map_err(|e| anyhow!("loading group {id}: {e:?}"))?
            {
                self.groups.insert(id, g);
            }
        }
        Ok(())
    }

    fn save_index(&self) {
        let mut ids: Vec<&String> = self.groups.keys().collect();
        ids.sort();
        let bytes = serde_json::to_vec(&ids).expect("ids");
        self.provider
            .storage
            .values
            .write()
            .expect("storage")
            .insert(INDEX_KEY.to_vec(), bytes);
    }

    /// Everything needed to open this device again. Secret: store it sealed.
    pub fn save(&self) -> Vec<u8> {
        self.save_index();
        let values = self.provider.storage.values.read().expect("storage");
        let map: HashMap<String, String> = values
            .iter()
            .map(|(k, v)| (b64_encode(k), b64_encode(v)))
            .collect();
        serde_json::to_vec(&map).expect("state")
    }

    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// A fresh key package for the server to hand to whoever adds this device.
    pub fn key_package(&self) -> Result<Vec<u8>> {
        let kp = KeyPackage::builder()
            .build(SUITE, &self.provider, &self.signer, self.credential.clone())
            .map_err(|e| anyhow!("making a key package: {e:?}"))?;
        kp.key_package()
            .tls_serialize_detached()
            .map_err(|e| anyhow!("encoding: {e}"))
    }

    fn config() -> MlsGroupCreateConfig {
        MlsGroupCreateConfig::builder()
            .ciphersuite(SUITE)
            .use_ratchet_tree_extension(true)
            .wire_format_policy(PURE_PLAINTEXT_WIRE_FORMAT_POLICY)
            .build()
    }

    /// Start a group with only this device in it (epoch 0).
    pub fn create(&mut self, group: &str) -> Result<()> {
        let g = MlsGroup::new_with_group_id(
            &self.provider,
            &self.signer,
            &Self::config(),
            gid(group),
            self.credential.clone(),
        )
        .map_err(|e| anyhow!("creating group {group}: {e:?}"))?;
        self.groups.insert(group.to_string(), g);
        Ok(())
    }

    /// The groups this device is in.
    pub fn groups(&self) -> impl Iterator<Item = &str> {
        self.groups.keys().map(String::as_str)
    }

    pub fn has(&self, group: &str) -> bool {
        self.groups.contains_key(group)
    }

    pub fn epoch(&self, group: &str) -> Option<u64> {
        self.groups.get(group).map(|g| g.epoch().as_u64())
    }

    /// The identities of the group's members.
    pub fn members(&self, group: &str) -> Vec<String> {
        self.groups
            .get(group)
            .map(|g| {
                g.members()
                    .map(|m| {
                        String::from_utf8_lossy(m.credential.serialized_content()).into_owned()
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The group's members by leaf index.
    pub fn leaves(&self, group: &str) -> Vec<(u32, String)> {
        self.groups
            .get(group)
            .map(|g| {
                g.members()
                    .map(|m| {
                        let id = String::from_utf8_lossy(m.credential.serialized_content());
                        (m.index.u32(), id.into_owned())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Commit adds (key packages) and removals (identities). The commit is
    /// pending until [`confirm`](Device::confirm) (the server accepted it) or
    /// [`discard`](Device::discard) (another commit won).
    pub fn commit(&mut self, group: &str, adds: &[Vec<u8>], removes: &[String]) -> Result<Commit> {
        let mut kps = Vec::new();
        for bytes in adds {
            let kp = KeyPackageIn::tls_deserialize_exact(bytes.as_slice())
                .map_err(|e| anyhow!("decoding a key package: {e}"))?
                .validate(self.provider.crypto(), ProtocolVersion::Mls10)
                .map_err(|e| anyhow!("invalid key package: {e:?}"))?;
            kps.push(kp);
        }
        let provider = &self.provider;
        let signer = &self.signer;
        let g = self
            .groups
            .get_mut(group)
            .with_context(|| format!("not in group {group}"))?;
        let epoch = g.epoch().as_u64();
        let leaves: Vec<LeafNodeIndex> = g
            .members()
            .filter(|m| {
                let id = String::from_utf8_lossy(m.credential.serialized_content()).into_owned();
                removes.contains(&id)
            })
            .map(|m| m.index)
            .collect();
        let bundle = g
            .commit_builder()
            .propose_adds(kps)
            .propose_removals(leaves)
            .force_self_update(true)
            .load_psks(provider.storage())
            .map_err(|e| anyhow!("commit: {e:?}"))?
            .build(provider.rand(), provider.crypto(), signer, |_| true)
            .map_err(|e| anyhow!("commit: {e:?}"))?
            .stage_commit(provider)
            .map_err(|e| anyhow!("commit: {e:?}"))?;
        let (commit, welcome, _) = bundle.into_messages();
        Ok(Commit {
            epoch,
            commit: ser(&commit)?,
            welcome: welcome.map(|w| ser(&w)).transpose()?,
        })
    }

    /// The server accepted this device's pending commit: move to the new epoch.
    pub fn confirm(&mut self, group: &str) -> Result<u64> {
        let provider = &self.provider;
        let g = self
            .groups
            .get_mut(group)
            .with_context(|| format!("not in group {group}"))?;
        g.merge_pending_commit(provider)
            .map_err(|e| anyhow!("applying our commit: {e:?}"))?;
        Ok(g.epoch().as_u64())
    }

    /// Another commit won: drop this device's pending one.
    pub fn discard(&mut self, group: &str) -> Result<()> {
        let provider = &self.provider;
        let g = self
            .groups
            .get_mut(group)
            .with_context(|| format!("not in group {group}"))?;
        g.clear_pending_commit(provider.storage())
            .map_err(|e| anyhow!("dropping our commit: {e:?}"))?;
        Ok(())
    }

    /// Apply someone else's commit. Returns the new epoch, or `None` when the
    /// commit removed this device (the group is forgotten then).
    pub fn process(&mut self, group: &str, message: &[u8]) -> Result<Option<u64>> {
        let msg = message_in(message)?
            .try_into_protocol_message()
            .map_err(|e| anyhow!("not a group message: {e:?}"))?;
        let provider = &self.provider;
        let g = self
            .groups
            .get_mut(group)
            .with_context(|| format!("not in group {group}"))?;
        let processed = g
            .process_message(provider, msg)
            .map_err(|e| anyhow!("processing: {e:?}"))?;
        match processed.into_content() {
            ProcessedMessageContent::StagedCommitMessage(staged) => {
                let removed = staged.self_removed();
                g.merge_staged_commit(provider, *staged)
                    .map_err(|e| anyhow!("applying: {e:?}"))?;
                if removed {
                    self.forget(group)?;
                    return Ok(None);
                }
                Ok(Some(g.epoch().as_u64()))
            }
            _ => bail!("expected a commit"),
        }
    }

    /// Join a group from a welcome. Returns the group's name and epoch. To
    /// rejoin a group this device is already in, [`forget`](Device::forget) it first.
    pub fn join(&mut self, welcome: &[u8]) -> Result<(String, u64)> {
        let w = match message_in(welcome)?.extract() {
            MlsMessageBodyIn::Welcome(w) => w,
            _ => bail!("not a welcome"),
        };
        let config = MlsGroupJoinConfig::builder()
            .use_ratchet_tree_extension(true)
            .wire_format_policy(PURE_PLAINTEXT_WIRE_FORMAT_POLICY)
            .build();
        let g = StagedWelcome::new_from_welcome(&self.provider, &config, w, None)
            .map_err(|e| anyhow!("welcome: {e:?}"))?
            .into_group(&self.provider)
            .map_err(|e| anyhow!("welcome: {e:?}"))?;
        let name = String::from_utf8_lossy(g.group_id().as_slice()).into_owned();
        let epoch = g.epoch().as_u64();
        self.groups.insert(name.clone(), g);
        Ok((name, epoch))
    }

    /// Forget a group (removed from it, or starting over).
    pub fn forget(&mut self, group: &str) -> Result<()> {
        if let Some(mut g) = self.groups.remove(group) {
            let _ = g.delete(self.provider.storage());
        }
        Ok(())
    }

    /// The current epoch's key for a purpose: (epoch, 32 bytes).
    pub fn key(&self, group: &str, purpose: Purpose) -> Result<(u64, [u8; 32])> {
        let g = self
            .groups
            .get(group)
            .with_context(|| format!("not in group {group}"))?;
        let k = g
            .export_secret(
                self.provider.crypto(),
                purpose.label(),
                group.as_bytes(),
                32,
            )
            .map_err(|e| anyhow!("exporting a key: {e:?}"))?;
        let mut out = [0u8; 32];
        out.copy_from_slice(&k);
        Ok((g.epoch().as_u64(), out))
    }
}

/// Where the list of group ids lives in storage.
const INDEX_KEY: &[u8] = b"fleetcomms/groups";

fn b64_encode(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn b64_decode(s: &str) -> Result<Vec<u8>> {
    use base64::Engine;
    Ok(base64::engine::general_purpose::STANDARD.decode(s)?)
}

fn ed25519_public(private: &[u8; 32]) -> [u8; 32] {
    ed25519_dalek::SigningKey::from_bytes(private)
        .verifying_key()
        .to_bytes()
}

/// Check a key package the server received: its credential must name
/// `identity` and its signature key must be `public_key`.
pub fn check_key_package(bytes: &[u8], identity: &str, public_key: &[u8]) -> Result<()> {
    let kp = KeyPackageIn::tls_deserialize_exact(bytes)
        .map_err(|e| anyhow!("decoding a key package: {e}"))?
        .validate(&RustCrypto::default(), ProtocolVersion::Mls10)
        .map_err(|e| anyhow!("invalid key package: {e:?}"))?;
    if kp.ciphersuite() != SUITE {
        bail!("unexpected cipher suite");
    }
    let leaf = kp.leaf_node();
    if leaf.credential().serialized_content() != identity.as_bytes() {
        bail!("the key package names another device");
    }
    if leaf.signature_key().as_slice() != public_key {
        bail!("the key package is not signed with this device's key");
    }
    Ok(())
}

/// What a commit does, as the delivery service reads it. Commits travel as
/// MLS public messages (handshake messages are not encrypted): the server is
/// not in the group, but it must see who is added and removed so that its
/// member list follows the real group. Members check the commit's signature
/// and the rest when they apply it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    /// Leaf index of the member who made the commit.
    pub sender: u32,
    /// Key packages added, byte for byte, in the commit's order.
    pub adds: Vec<Vec<u8>>,
    /// Leaf indexes removed.
    pub removes: Vec<u32>,
}

/// Read a commit for `group` at `epoch`. Only commits from a member, with
/// inline Add and Remove proposals (and the committer's own path), pass.
pub fn read_commit(bytes: &[u8], group: &str, epoch: u64) -> Result<CommitInfo> {
    use openmls::prelude::tls_codec::VLBytes;
    // The whole message must be well formed.
    match message_in(bytes)?.extract() {
        MlsMessageBodyIn::PublicMessage(_) => {}
        _ => bail!("a commit must be an unencrypted MLS handshake message"),
    }
    fn de<T: TlsDeserialize>(r: &mut &[u8]) -> Result<T> {
        T::tls_deserialize(r).map_err(|e| anyhow!("decoding the commit: {e}"))
    }
    let r = &mut &bytes[..];
    if de::<u16>(r)? != 1 {
        bail!("unknown MLS version");
    }
    if de::<u16>(r)? != 1 {
        bail!("a commit must be an unencrypted MLS handshake message");
    }
    if de::<VLBytes>(r)?.as_slice() != group.as_bytes() {
        bail!("the commit is for another group");
    }
    if de::<u64>(r)? != epoch {
        bail!("the commit is for another epoch");
    }
    // Sender: 1 = member, then its leaf index.
    if de::<u8>(r)? != 1 {
        bail!("the commit is not from a member");
    }
    let sender = de::<u32>(r)?;
    let _authenticated_data = de::<VLBytes>(r)?;
    // Content type 3 = commit.
    if de::<u8>(r)? != 3 {
        bail!("not a commit");
    }
    let proposals = de::<VLBytes>(r)?;
    let p = &mut proposals.as_slice();
    let mut info = CommitInfo {
        sender,
        adds: Vec::new(),
        removes: Vec::new(),
    };
    while !p.is_empty() {
        // 1 = the proposal itself (2 would be a reference to one sent before).
        if de::<u8>(p)? != 1 {
            bail!("the commit refers to proposals sent separately");
        }
        match de::<u16>(p)? {
            // Add
            1 => {
                let start = *p;
                de::<KeyPackageIn>(p)?;
                info.adds.push(start[..start.len() - p.len()].to_vec());
            }
            // Remove
            3 => info.removes.push(de::<u32>(p)?),
            other => bail!("the commit holds a proposal of type {other}"),
        }
    }
    Ok(info)
}

/// The key package reference a welcome names its new member by.
pub fn key_package_ref(key_package: &[u8]) -> Result<Vec<u8>> {
    let crypto = RustCrypto::default();
    let kp = KeyPackageIn::tls_deserialize_exact(key_package)
        .map_err(|e| anyhow!("decoding a key package: {e}"))?
        .validate(&crypto, ProtocolVersion::Mls10)
        .map_err(|e| anyhow!("invalid key package: {e:?}"))?;
    let r = kp
        .hash_ref(&crypto)
        .map_err(|e| anyhow!("key package reference: {e:?}"))?;
    Ok(r.as_slice().to_vec())
}

/// The key package references a welcome is for.
pub fn welcome_members(welcome: &[u8]) -> Result<Vec<Vec<u8>>> {
    match message_in(welcome)?.extract() {
        MlsMessageBodyIn::Welcome(w) => Ok(w
            .secrets()
            .iter()
            .map(|s| s.new_member().as_slice().to_vec())
            .collect()),
        _ => bail!("not a welcome"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, seed: u8) -> (Device, [u8; 32]) {
        let key = [seed; 32];
        (Device::open(name, &key, None).unwrap(), key)
    }

    #[test]
    fn members_share_keys_and_removed_members_lose_them() {
        let (mut a, _) = device("ann/1", 1);
        let (mut b, b_key) = device("bob/1", 2);
        let (mut c, _) = device("cat/1", 3);

        a.create("g_1").unwrap();
        let kp = b.key_package().unwrap();
        check_key_package(&kp, "bob/1", &ed25519_public(&b_key)).unwrap();
        assert!(check_key_package(&kp, "cat/1", &ed25519_public(&b_key)).is_err());
        assert!(check_key_package(&kp, "bob/1", &[0u8; 32]).is_err());

        let add_b = a.commit("g_1", &[kp], &[]).unwrap();
        assert_eq!(add_b.epoch, 0);
        assert_eq!(a.confirm("g_1").unwrap(), 1);
        let (name, epoch) = b.join(add_b.welcome.as_ref().unwrap()).unwrap();
        assert_eq!((name.as_str(), epoch), ("g_1", 1));
        assert_eq!(
            a.key("g_1", Purpose::Voice).unwrap(),
            b.key("g_1", Purpose::Voice).unwrap()
        );
        assert_ne!(
            a.key("g_1", Purpose::Voice).unwrap().1,
            a.key("g_1", Purpose::Chat).unwrap().1
        );

        // Bob adds Cat; Ann follows the commit.
        let add_c = b.commit("g_1", &[c.key_package().unwrap()], &[]).unwrap();
        b.confirm("g_1").unwrap();
        assert_eq!(a.process("g_1", &add_c.commit).unwrap(), Some(2));
        c.join(add_c.welcome.as_ref().unwrap()).unwrap();
        let mut members = c.members("g_1");
        members.sort();
        assert_eq!(members, ["ann/1", "bob/1", "cat/1"]);

        // Ann removes Bob: Bob learns it, the others move on without him.
        let old = b.key("g_1", Purpose::Chat).unwrap();
        let rm = a.commit("g_1", &[], &["bob/1".to_string()]).unwrap();
        assert!(rm.welcome.is_none());
        a.confirm("g_1").unwrap();
        assert_eq!(c.process("g_1", &rm.commit).unwrap(), Some(3));
        assert_eq!(b.process("g_1", &rm.commit).unwrap(), None);
        assert!(!b.has("g_1"));
        let new = a.key("g_1", Purpose::Chat).unwrap();
        assert_eq!(new, c.key("g_1", Purpose::Chat).unwrap());
        assert_ne!(new.1, old.1);
    }

    #[test]
    fn a_losing_commit_is_discarded() {
        let (mut a, _) = device("ann/1", 1);
        let (mut b, _) = device("bob/1", 2);
        let (c, _) = device("cat/1", 3);
        let (d, _) = device("dan/1", 4);
        a.create("g").unwrap();
        let w = a.commit("g", &[b.key_package().unwrap()], &[]).unwrap();
        a.confirm("g").unwrap();
        b.join(w.welcome.as_ref().unwrap()).unwrap();

        // Both commit at epoch 1; the server takes Ann's.
        let ours = a.commit("g", &[c.key_package().unwrap()], &[]).unwrap();
        let theirs = b.commit("g", &[d.key_package().unwrap()], &[]).unwrap();
        assert_eq!(ours.epoch, theirs.epoch);
        a.confirm("g").unwrap();
        b.discard("g").unwrap();
        assert_eq!(b.process("g", &ours.commit).unwrap(), Some(2));
        assert_eq!(
            a.key("g", Purpose::Voice).unwrap(),
            b.key("g", Purpose::Voice).unwrap()
        );
    }

    #[test]
    fn state_survives_a_restart_and_a_rejoin_works() {
        let (mut a, a_key) = device("ann/1", 1);
        let (b, b_key) = device("bob/1", 2);
        a.create("c_1").unwrap();
        // A key package made before the restart still joins after it.
        let kp = b.key_package().unwrap();
        let b_state = b.save();
        let mut b = Device::open("bob/1", &b_key, Some(&b_state)).unwrap();
        let w = a.commit("c_1", &[kp], &[]).unwrap();
        a.confirm("c_1").unwrap();
        b.join(w.welcome.as_ref().unwrap()).unwrap();

        let a = Device::open("ann/1", &a_key, Some(&a.save())).unwrap();
        let mut b = Device::open("bob/1", &b_key, Some(&b.save())).unwrap();
        assert_eq!(a.epoch("c_1"), Some(1));
        assert_eq!(
            a.key("c_1", Purpose::Chat).unwrap(),
            b.key("c_1", Purpose::Chat).unwrap()
        );

        // Bob's state broke: Ann takes his old leaf out and adds him again,
        // in one commit.
        let mut a = a;
        b.forget("c_1").unwrap();
        let w = a
            .commit("c_1", &[b.key_package().unwrap()], &["bob/1".to_string()])
            .unwrap();
        a.confirm("c_1").unwrap();
        b.join(w.welcome.as_ref().unwrap()).unwrap();
        assert_eq!(
            a.key("c_1", Purpose::Chat).unwrap(),
            b.key("c_1", Purpose::Chat).unwrap()
        );
    }

    /// The leaf a new member gets: the leftmost one nobody holds.
    fn next_leaf(taken: &[u32]) -> u32 {
        (0..).find(|l| !taken.contains(l)).unwrap()
    }

    #[test]
    fn the_server_reads_what_a_commit_really_does() {
        let (mut a, _) = device("ann/1", 1);
        let devices: Vec<Device> = (2..6).map(|i| device(&format!("d/{i}"), i).0).collect();
        a.create("g").unwrap();
        // The server's own picture of the tree.
        let mut leaves: Vec<(u32, String)> = vec![(0, "ann/1".into())];

        let kps: Vec<Vec<u8>> = devices.iter().map(|d| d.key_package().unwrap()).collect();
        let c = a.commit("g", &kps, &[]).unwrap();
        let info = read_commit(&c.commit, "g", 0).unwrap();
        assert_eq!(info.sender, 0);
        assert_eq!(info.adds, kps);
        assert!(info.removes.is_empty());
        assert!(read_commit(&c.commit, "g", 1).is_err());
        assert!(read_commit(&c.commit, "h", 0).is_err());
        let mut refs = welcome_members(c.welcome.as_ref().unwrap()).unwrap();
        let mut want: Vec<_> = kps.iter().map(|k| key_package_ref(k).unwrap()).collect();
        refs.sort();
        want.sort();
        assert_eq!(refs, want);
        a.confirm("g").unwrap();
        for d in &devices {
            let taken: Vec<u32> = leaves.iter().map(|l| l.0).collect();
            leaves.push((next_leaf(&taken), d.identity().to_string()));
        }
        let mut real = a.leaves("g");
        real.sort();
        leaves.sort();
        assert_eq!(real, leaves);

        // Take two out and put a new one in, in one commit: the new one
        // fills the leftmost free leaf.
        let (e, _) = device("eve/1", 9);
        let kp = e.key_package().unwrap();
        let c = a
            .commit(
                "g",
                std::slice::from_ref(&kp),
                &["d/2".to_string(), "d/4".to_string()],
            )
            .unwrap();
        let info = read_commit(&c.commit, "g", 1).unwrap();
        let mut removed: Vec<String> = info
            .removes
            .iter()
            .map(|r| leaves.iter().find(|l| l.0 == *r).unwrap().1.clone())
            .collect();
        removed.sort();
        assert_eq!(removed, ["d/2", "d/4"]);
        assert_eq!(info.adds, [kp]);
        a.confirm("g").unwrap();
        leaves.retain(|l| !info.removes.contains(&l.0));
        let taken: Vec<u32> = leaves.iter().map(|l| l.0).collect();
        leaves.push((next_leaf(&taken), "eve/1".into()));
        let mut real = a.leaves("g");
        real.sort();
        leaves.sort();
        assert_eq!(real, leaves);

        // A welcome or a key package is not a commit.
        assert!(read_commit(c.welcome.as_ref().unwrap(), "g", 1).is_err());
        assert!(read_commit(&e.key_package().unwrap(), "g", 1).is_err());
    }
}
