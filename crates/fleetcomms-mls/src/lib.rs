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

    /// The group's GroupInfo with its ratchet tree, signed by this device,
    /// for the server to start following the group.
    pub fn group_info(&self, group: &str) -> Result<Vec<u8>> {
        let g = self
            .groups
            .get(group)
            .with_context(|| format!("not in group {group}"))?;
        let info = g
            .export_group_info(self.provider.crypto(), &self.signer, true)
            .map_err(|e| anyhow!("group info: {e:?}"))?;
        ser(&info)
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

/// A member of a group as the delivery service sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub leaf: u32,
    pub identity: String,
    /// The member's Ed25519 public key.
    pub signature_key: Vec<u8>,
}

/// What a verified commit did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// The member who signed it.
    pub sender: Seen,
    /// Members taken out.
    pub removed: Vec<Seen>,
    /// Members added (with the key package each was added with, byte for byte).
    pub added: Vec<(Seen, Vec<u8>)>,
}

/// The delivery service's copy of a group's public state: the ratchet tree,
/// group context and transcript hashes, without any secret (openmls'
/// `PublicGroup`). With it the server verifies each commit as members do,
/// except for what needs the epoch secret (RFC 9750, section 5.3): the
/// signature over the commit and the group context, the proposals, the
/// update path's leaf node and parent hashes, and the new tree. Only a
/// commit that passes moves the server's state on.
///
/// Handshake messages are sent unencrypted (MLS public messages) for this;
/// they hold no secrets.
pub struct Observer {
    storage: MemoryStorage,
    group: PublicGroup,
}

fn seen(m: Member) -> Seen {
    Seen {
        leaf: m.index.u32(),
        identity: String::from_utf8_lossy(m.credential.serialized_content()).into_owned(),
        signature_key: m.signature_key,
    }
}

impl Observer {
    /// Start following a group from a GroupInfo with the ratchet tree in it,
    /// signed by a member (the creator, at epoch 0). The signature, the tree
    /// and its hashes are checked.
    pub fn start(group_info: &[u8]) -> Result<Self> {
        let info = match message_in(group_info)?.extract() {
            MlsMessageBodyIn::GroupInfo(g) => g,
            _ => bail!("not a group info"),
        };
        if info.ciphersuite() != SUITE {
            bail!("unexpected cipher suite");
        }
        let tree = info
            .extensions()
            .ratchet_tree()
            .context("the group info has no ratchet tree")?
            .ratchet_tree()
            .clone();
        let storage = MemoryStorage::default();
        let (group, _) = PublicGroup::from_external(
            &RustCrypto::default(),
            &storage,
            tree,
            info,
            ProposalStore::new(),
        )
        .map_err(|e| anyhow!("the group info does not check out: {e:?}"))?;
        Ok(Self { storage, group })
    }

    /// Open what [`save`](Observer::save) wrote.
    pub fn load(state: &[u8], group: &str) -> Result<Self> {
        let storage = MemoryStorage::default();
        {
            let map: HashMap<String, String> =
                serde_json::from_slice(state).context("reading a group's public state")?;
            let mut values = storage.values.write().expect("storage");
            for (k, v) in map {
                values.insert(b64_decode(&k)?, b64_decode(&v)?);
            }
        }
        let group = PublicGroup::load(&storage, &gid(group))
            .map_err(|e| anyhow!("loading the group's public state: {e:?}"))?
            .context("no public state for this group")?;
        Ok(Self { storage, group })
    }

    pub fn save(&self) -> Vec<u8> {
        let values = self.storage.values.read().expect("storage");
        let map: HashMap<String, String> = values
            .iter()
            .map(|(k, v)| (b64_encode(k), b64_encode(v)))
            .collect();
        serde_json::to_vec(&map).expect("state")
    }

    pub fn group(&self) -> String {
        String::from_utf8_lossy(self.group.group_id().as_slice()).into_owned()
    }

    pub fn epoch(&self) -> u64 {
        self.group.group_context().epoch().as_u64()
    }

    pub fn members(&self) -> Vec<Seen> {
        self.group.members().map(seen).collect()
    }

    fn at(&self, leaf: LeafNodeIndex) -> Result<Seen> {
        self.group
            .members()
            .find(|m| m.index == leaf)
            .map(seen)
            .with_context(|| format!("no member at leaf {}", leaf.u32()))
    }

    /// Verify a commit against the current state and, only if it passes,
    /// move to the next epoch. A commit that fails leaves the state as it was.
    pub fn apply(&mut self, commit: &[u8]) -> Result<Verified> {
        let msg = match message_in(commit)?.extract() {
            MlsMessageBodyIn::PublicMessage(m) => ProtocolMessage::from(m),
            _ => bail!("a commit must be an unencrypted MLS handshake message"),
        };
        let processed = self
            .group
            .process_message(&RustCrypto::default(), msg)
            .map_err(|e| anyhow!("the commit does not verify: {e:?}"))?;
        let sender = match processed.sender() {
            Sender::Member(leaf) => self.at(*leaf)?,
            _ => bail!("the commit is not from a member"),
        };
        let staged = match processed.into_content() {
            ProcessedMessageContent::StagedCommitMessage(staged) => staged,
            _ => bail!("not a commit"),
        };
        for p in staged.queued_proposals() {
            match p.proposal() {
                Proposal::Add(_) | Proposal::Remove(_) => {}
                other => bail!("the commit holds a {:?} proposal", other.proposal_type()),
            }
        }
        // The committer's new leaf must still be the same device and key.
        if let Some(leaf) = staged.update_path_leaf_node()
            && (leaf.credential().serialized_content() != sender.identity.as_bytes()
                || leaf.signature_key().as_slice() != sender.signature_key.as_slice())
        {
            bail!("the commit changes the committer's identity");
        }
        let removed = staged
            .remove_proposals()
            .map(|r| self.at(r.remove_proposal().removed()))
            .collect::<Result<Vec<_>>>()?;
        let mut adds = Vec::new();
        for a in staged.add_proposals() {
            let kp = a.add_proposal().key_package();
            let bytes = kp
                .tls_serialize_detached()
                .map_err(|e| anyhow!("encoding: {e}"))?;
            let leaf = kp.leaf_node();
            adds.push((
                leaf.credential().serialized_content().to_vec(),
                leaf.signature_key().as_slice().to_vec(),
                bytes,
            ));
        }
        self.group
            .merge_commit(&self.storage, *staged)
            .map_err(|e| anyhow!("applying the commit: {e:?}"))?;
        let now = self.members();
        let added = adds
            .into_iter()
            .map(|(identity, key, bytes)| {
                now.iter()
                    .find(|m| m.identity.as_bytes() == identity && m.signature_key == key)
                    .cloned()
                    .map(|m| (m, bytes))
                    .context("an added member is not in the tree")
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Verified {
            sender,
            removed,
            added,
        })
    }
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

    fn sorted(mut v: Vec<(u32, String)>) -> Vec<(u32, String)> {
        v.sort();
        v
    }

    fn view(o: &Observer) -> Vec<(u32, String)> {
        sorted(
            o.members()
                .into_iter()
                .map(|m| (m.leaf, m.identity))
                .collect(),
        )
    }

    #[test]
    fn the_server_verifies_commits_and_follows_the_group() {
        let (mut a, a_key) = device("ann/1", 1);
        let devices: Vec<Device> = (2..6).map(|i| device(&format!("d/{i}"), i).0).collect();
        a.create("g").unwrap();
        let mut o = Observer::start(&a.group_info("g").unwrap()).unwrap();
        assert_eq!((o.group().as_str(), o.epoch()), ("g", 0));
        assert_eq!(o.members()[0].signature_key, ed25519_public(&a_key));

        let kps: Vec<Vec<u8>> = devices.iter().map(|d| d.key_package().unwrap()).collect();
        let c = a.commit("g", &kps, &[]).unwrap();
        let mut refs = welcome_members(c.welcome.as_ref().unwrap()).unwrap();
        let mut want: Vec<_> = kps.iter().map(|k| key_package_ref(k).unwrap()).collect();
        refs.sort();
        want.sort();
        assert_eq!(refs, want);
        let v = o.apply(&c.commit).unwrap();
        a.confirm("g").unwrap();
        assert_eq!(v.sender.identity, "ann/1");
        assert!(v.removed.is_empty());
        assert_eq!(v.added.iter().map(|x| x.1.clone()).collect::<Vec<_>>(), kps);
        assert_eq!(o.epoch(), 1);
        assert_eq!(view(&o), sorted(a.leaves("g")));
        // The same commit again is for an epoch that is over.
        assert!(o.apply(&c.commit).is_err());

        // State survives a save.
        let mut o = Observer::load(&o.save(), "g").unwrap();

        // A commit whose signature was altered is refused, and nothing moves.
        let (e, _) = device("eve/1", 9);
        let c = a
            .commit("g", &[e.key_package().unwrap()], &["d/2".to_string()])
            .unwrap();
        // The message ends with signature (64 bytes), confirmation tag and
        // membership tag (32 bytes each), each after a one-byte length.
        let mut bad = c.commit.clone();
        let n = bad.len();
        bad[n - 66 - 10] ^= 1;
        let err = o.apply(&bad).unwrap_err().to_string();
        assert!(err.contains("Signature"), "{err}");
        // A wrong confirmation tag needs the epoch secret to see: the server
        // cannot tell (members refuse it, see `process`).
        let mut tag = c.commit.clone();
        tag[n - 33 - 10] ^= 1;
        let mut probe = Observer::load(&o.save(), "g").unwrap();
        assert!(probe.apply(&tag).is_ok(), "only members can check the tag");
        // So is one whose content was altered under a good signature.
        let mut bad = c.commit.clone();
        bad[40] ^= 1;
        assert!(o.apply(&bad).is_err());
        assert_eq!(o.epoch(), 1);
        assert_eq!(view(&o), sorted(a.leaves("g")));

        // A commit signed by a real member but made from another state of
        // the group (a fork with the same name and epoch) does not verify:
        // the signature covers the group context, tree hash included.
        let (mut fork, _) = device("ann/1", 1);
        fork.create("g").unwrap();
        fork.commit("g", &[], &[]).unwrap();
        fork.confirm("g").unwrap();
        assert_eq!(fork.epoch("g"), Some(1));
        let f = fork.commit("g", &[], &[]).unwrap();
        assert!(o.apply(&f.commit).is_err());
        assert_eq!(o.epoch(), 1);

        // The real commit passes: one out, one in, as the tree says.
        let v = o.apply(&c.commit).unwrap();
        a.confirm("g").unwrap();
        assert_eq!(v.removed[0].identity, "d/2");
        assert_eq!(v.added[0].0.identity, "eve/1");
        assert_eq!(view(&o), sorted(a.leaves("g")));

        // A welcome or a key package is not a commit.
        assert!(o.apply(c.welcome.as_ref().unwrap()).is_err());
        assert!(o.apply(&e.key_package().unwrap()).is_err());
    }
}
