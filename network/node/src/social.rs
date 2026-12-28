//! Estado social de RSC Chain.
//!
//! La wallet firma el texto con `CryptoDomain::AccountIdentity` (byte de
//! dominio `8`). El teléfono manda `firma (64) || clave pública (32) || mensaje`.
//! En un bloque ese mismo sobre va precedido por [`rsc_ledger::SOCIAL_ENVELOPE_PREFIX`].
//!
//! El mensaje firmado, en UTF-8, es exactamente:
//!
//! ```text
//! RSC || 0x01 0x00 || 0x08 || <texto>
//! ```
//!
//! Un chat confidencial no entra en el texto. `RSC/SOCIAL_MAIL/V1` solo lleva
//! origen, destino y el SHA-256 del sobre. El sobre cifrado vive en el buzón
//! del nodo, no en el bloque.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rsc_crypto::{sign, verify, CryptoDomain, PrivateKey, PublicKey, Signature};
use rsc_ledger::SOCIAL_ENVELOPE_PREFIX;
use rsc_state::derive_account_id;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const MAILBOX_PREFIX: &[u8] = b"RSC/SOCIAL/MAILBOX/V1\n";
const PAGE: usize = 20;
const MAIL_PAGE: usize = 50;
const MAX_PER_BLOCK: usize = 32;
const MAX_TEXT: usize = 4_000;
const MAX_CIPHER: usize = 48_000;
/// Tope de un archivo que viaja en base64 por `rsc_putSocialMedia` / `rsc_getSocialMedia`.
pub const MAX_MEDIA: usize = 700_000;
/// Tope de un archivo subido por `POST /media`. Se descarga por `GET /media/<hash>` (Caddy, con Range).
pub const MAX_UPLOAD: usize = 50 * 1024 * 1024;

const PREFIX_PROFILE: &str = "RSC/SOCIAL_PROFILE/V1";
const PREFIX_CHAT: &str = "RSC/SOCIAL_CHAT_KEY/V1";
const PREFIX_POST: &str = "RSC/SOCIAL_POST/V1";
const PREFIX_FOLLOW: &str = "RSC/SOCIAL_FOLLOW/V1";
const PREFIX_BLOCK: &str = "RSC/SOCIAL_BLOCK/V1";
const PREFIX_REACT: &str = "RSC/SOCIAL_REACT/V1";
const PREFIX_MAIL: &str = "RSC/SOCIAL_MAIL/V1";
const PREFIX_POST_STATE: &str = "RSC/SOCIAL_POST_STATE/V1";
const PREFIX_STORY: &str = "RSC/SOCIAL_STORY/V1";
const PREFIX_STORY_VIEW: &str = "RSC/SOCIAL_STORY_VIEW/V1";
const STORY_TTL: u64 = 24 * 60 * 60;
const CLOCK_SKEW: u64 = 600;

#[derive(Debug)]
pub enum SocialError {
    Invalid,
    Rejected,
    NotFound,
    Internal,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Profile {
    name: String,
    handle: String,
    bio: String,
    link: String,
    photo_hash: String,
    #[serde(default)]
    chat_public_key: String,
    #[serde(default)]
    highlights: Vec<Highlight>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Highlight {
    title: String,
    #[serde(default)]
    cover_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Post {
    author: String,
    text: String,
    media_hashes: Vec<String>,
    audience: String,
    community: String,
    timestamp: u64,
    #[serde(default)]
    block_hash: String,
    #[serde(default)]
    block_height: u64,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    pinned: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Story {
    author: String,
    media_hash: String,
    text: String,
    timestamp: u64,
    #[serde(default)]
    block_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Notice {
    id: String,
    kind: String,
    actor: String,
    #[serde(default)]
    post_hash: String,
    #[serde(default)]
    source_hash: String,
    #[serde(default)]
    text: String,
    timestamp: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Comment {
    author: String,
    post_hash: String,
    text: String,
    timestamp: u64,
    #[serde(default)]
    block_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Mail {
    mail_hash: String,
    from: String,
    to: String,
    envelope_hash: String,
    #[serde(default)]
    ciphertext: String,
    timestamp: u64,
    #[serde(default)]
    block_hash: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Disk {
    #[serde(default)]
    profiles: BTreeMap<String, Profile>,
    #[serde(default)]
    handles: BTreeMap<String, String>,
    #[serde(default)]
    following: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    followers: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    blocks: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    posts: BTreeMap<String, Post>,
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    likes: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    reposts: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    views: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    comments: BTreeMap<String, Comment>,
    #[serde(default)]
    comment_order: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    mail: Vec<Mail>,
    #[serde(default)]
    pending_cipher: BTreeMap<String, String>,
    #[serde(default)]
    seen: BTreeSet<String>,
    #[serde(default)]
    queued: Vec<String>,
    #[serde(default)]
    wires: BTreeMap<String, String>,
    #[serde(default)]
    stories: BTreeMap<String, Story>,
    #[serde(default)]
    story_order: Vec<String>,
    #[serde(default)]
    story_views: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    notices: BTreeMap<String, Vec<Notice>>,
}

pub struct SocialBook {
    path: Option<PathBuf>,
    media_dir: Option<PathBuf>,
    inner: Mutex<Disk>,
    memory_media: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl SocialBook {
    pub fn open(data_dir: impl AsRef<Path>) -> Self {
        let dir = data_dir.as_ref();
        let path = dir.join("social.json");
        let media_dir = dir.join("social-media");
        let _ = fs::create_dir_all(&media_dir);
        let inner = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path: Some(path),
            media_dir: Some(media_dir),
            inner: Mutex::new(inner),
            memory_media: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn memory() -> Self {
        Self {
            path: None,
            media_dir: None,
            inner: Mutex::new(Disk::default()),
            memory_media: Mutex::new(BTreeMap::new()),
        }
    }

    /// Acepta un sobre firmado en el nodo que lo recibió. Queda en cola para el próximo bloque.
    pub fn apply_local(&self, raw: &[u8], now: u64) -> Result<String, SocialError> {
        self.ingest(raw, "", 0, now, true)
    }

    /// Un par ya vio el sobre. No lo vuelve a sellar.
    pub fn ingest_remote(&self, raw: &[u8], now: u64) -> Result<String, SocialError> {
        self.ingest(raw, "", 0, now, false)
    }

    /// El sobre ya está dentro de un bloque.
    pub fn ingest_included(
        &self,
        raw: &[u8],
        block_hash: &str,
        block_height: u64,
        timestamp: u64,
    ) -> Result<String, SocialError> {
        self.ingest(raw, block_hash, block_height, timestamp, false)
    }

    pub fn put_mail(
        &self,
        raw: &[u8],
        ciphertext_b64: &str,
        now: u64,
    ) -> Result<String, SocialError> {
        let (_message_hash, message) = peek(raw)?;
        let lines = lines_of(&message);
        if lines.first().copied() != Some(PREFIX_MAIL) {
            return Err(SocialError::Invalid);
        }
        let cipher = decode_b64(ciphertext_b64)?;
        if cipher.is_empty() || cipher.len() > MAX_CIPHER {
            return Err(SocialError::Invalid);
        }
        let digest = hex(&rsc_crypto::hash(&cipher).to_bytes());
        let signed_hash = lines.get(3).copied().unwrap_or("");
        if !same_str(&digest, signed_hash) {
            return Err(SocialError::Rejected);
        }
        let hash = self.apply_local(raw, now)?;
        let mut guard = self.lock()?;
        if let Some(mail) = guard.mail.iter_mut().find(|mail| mail.mail_hash == hash) {
            mail.ciphertext = ciphertext_b64.to_string();
        }
        guard.pending_cipher.insert(digest, ciphertext_b64.to_string());
        drop(guard);
        self.save()?;
        let _ = message_hash;
        Ok(hash)
    }

    pub fn ingest_mailbox(&self, frame: &[u8]) -> Result<(), SocialError> {
        let text = std::str::from_utf8(frame).map_err(|_| SocialError::Invalid)?;
        let rest = text
            .strip_prefix("RSC/SOCIAL/MAILBOX/V1\n")
            .ok_or(SocialError::Invalid)?;
        let (envelope_hash, b64) = rest.split_once('\n').ok_or(SocialError::Invalid)?;
        if !is_sha256(envelope_hash) {
            return Err(SocialError::Invalid);
        }
        let cipher = decode_b64(b64)?;
        if hex(&rsc_crypto::hash(&cipher).to_bytes()) != envelope_hash {
            return Err(SocialError::Rejected);
        }
        let mut guard = self.lock()?;
        for mail in guard.mail.iter_mut() {
            if mail.envelope_hash == envelope_hash && mail.ciphertext.is_empty() {
                mail.ciphertext = b64.to_string();
            }
        }
        guard
            .pending_cipher
            .insert(envelope_hash.to_string(), b64.to_string());
        drop(guard);
        self.save()
    }

    pub fn mailbox_frame(&self, mail_hash: &str) -> Option<Vec<u8>> {
        let guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        let mail = guard.mail.iter().find(|mail| mail.mail_hash == mail_hash)?;
        if mail.ciphertext.is_empty() {
            return None;
        }
        let mut out = MAILBOX_PREFIX.to_vec();
        out.extend(mail.envelope_hash.as_bytes());
        out.push(b'\n');
        out.extend(mail.ciphertext.as_bytes());
        Some(out)
    }

    pub fn wire_of(&self, hash: &str) -> Option<Vec<u8>> {
        let guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        guard.wires.get(hash).and_then(|hex_wire| decode_hex(hex_wire))
    }

    pub fn queued_wires(&self) -> Vec<Vec<u8>> {
        let guard = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        guard
            .queued
            .iter()
            .take(MAX_PER_BLOCK)
            .filter_map(|hash| guard.wires.get(hash))
            .filter_map(|hex_wire| decode_hex(hex_wire))
            .collect()
    }

    pub fn mark_anchored(&self, wires: &[Vec<u8>], block_hash: &str, block_height: u64) {
        let Ok(mut guard) = self.lock() else {
            return;
        };
        for wire in wires {
            let Some(hash) = message_hash(wire) else {
                continue;
            };
            guard.queued.retain(|queued| queued != &hash);
            if let Some(post) = guard.posts.get_mut(&hash) {
                post.block_hash = block_hash.to_string();
                post.block_height = block_height;
            }
            if let Some(comment) = guard.comments.get_mut(&hash) {
                comment.block_hash = block_hash.to_string();
            }
            if let Some(mail) = guard.mail.iter_mut().find(|mail| mail.mail_hash == hash) {
                mail.block_hash = block_hash.to_string();
            }
        }
        drop(guard);
        let _ = self.save();
    }

    pub fn put_media(&self, bytes: &[u8]) -> Result<String, SocialError> {
        self.store_media(bytes, MAX_MEDIA)
    }

    pub fn put_large_media(&self, bytes: &[u8]) -> Result<String, SocialError> {
        self.store_media(bytes, MAX_UPLOAD)
    }

    fn store_media(&self, bytes: &[u8], max: usize) -> Result<String, SocialError> {
        if bytes.is_empty() || bytes.len() > max {
            return Err(SocialError::Invalid);
        }
        let hash = hex(&rsc_crypto::hash(bytes).to_bytes());
        if let Some(dir) = &self.media_dir {
            let path = dir.join(&hash);
            if !path.exists() {
                // Caddy sirve esta carpeta tal cual: el archivo aparece completo o no aparece.
                let tmp_dir = dir.with_extension("tmp");
                fs::create_dir_all(&tmp_dir).map_err(|_| SocialError::Internal)?;
                let tmp = tmp_dir.join(&hash);
                fs::write(&tmp, bytes).map_err(|_| SocialError::Internal)?;
                fs::rename(&tmp, &path).map_err(|_| SocialError::Internal)?;
            }
        } else {
            self.memory_media
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .insert(hash.clone(), bytes.to_vec());
        }
        Ok(hash)
    }

    /// Tamaño y primeros bytes, sin leer el archivo entero.
    pub fn media_head(&self, hash: &str) -> Result<(u64, Vec<u8>), SocialError> {
        if !is_sha256(hash) {
            return Err(SocialError::Invalid);
        }
        if let Some(dir) = &self.media_dir {
            use std::io::Read;
            let mut file = fs::File::open(dir.join(hash)).map_err(|_| SocialError::NotFound)?;
            let size = file.metadata().map_err(|_| SocialError::Internal)?.len();
            let mut head = vec![0u8; 16];
            let read = file.read(&mut head).map_err(|_| SocialError::Internal)?;
            head.truncate(read);
            Ok((size, head))
        } else {
            let guard = self.memory_media.lock().unwrap_or_else(|err| err.into_inner());
            let bytes = guard.get(hash).ok_or(SocialError::NotFound)?;
            Ok((bytes.len() as u64, bytes.iter().take(16).copied().collect()))
        }
    }

    pub fn get_media(&self, hash: &str) -> Result<Vec<u8>, SocialError> {
        if !is_sha256(hash) {
            return Err(SocialError::Invalid);
        }
        if let Some(dir) = &self.media_dir {
            fs::read(dir.join(hash)).map_err(|_| SocialError::NotFound)
        } else {
            self.memory_media
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .get(hash)
                .cloned()
                .ok_or(SocialError::NotFound)
        }
    }

    pub fn profile(&self, account: &str) -> Result<Value, SocialError> {
        let account = canonical_account(account)?;
        let guard = self.lock()?;
        Ok(profile_json(&guard, &account))
    }

    pub fn profile_by_handle(&self, handle: &str) -> Result<Value, SocialError> {
        let key = handle.trim().trim_start_matches('@').to_ascii_lowercase();
        let guard = self.lock()?;
        let account = guard.handles.get(&key).ok_or(SocialError::NotFound)?;
        Ok(profile_json(&guard, account))
    }

    pub fn feed(&self, account: &str, tab: &str, after: Option<&str>) -> Result<Value, SocialError> {
        let account = canonical_account(account)?;
        if !matches!(tab, "for_you" | "following" | "communities") {
            return Err(SocialError::Invalid);
        }
        let guard = self.lock()?;
        let mut chosen = Vec::new();
        for hash in guard.order.iter().rev() {
            let Some(post) = guard.posts.get(hash) else {
                continue;
            };
            if post.deleted || post.paused || !visible(&guard, &account, post) {
                continue;
            }
            let follow = guard
                .following
                .get(&account)
                .map(|set| set.contains(&post.author))
                .unwrap_or(false);
            let own = post.author == account;
            let show = match tab {
                "for_you" => post.audience == "public" || own,
                "following" => {
                    (follow || own)
                        && (post.audience == "public" || post.audience == "followers" || own)
                }
                "communities" => {
                    !post.community.is_empty()
                        && (post.audience == "public" || post.audience == "community")
                }
                _ => false,
            };
            if show {
                chosen.push(hash.clone());
            }
        }
        let start = match after {
            None => 0,
            Some(hash) => chosen
                .iter()
                .position(|item| item == hash)
                .map(|index| index + 1)
                .unwrap_or(chosen.len()),
        };
        let posts: Vec<Value> = chosen
            .iter()
            .skip(start)
            .take(PAGE)
            .filter_map(|hash| post_json(&guard, hash))
            .collect();
        Ok(json!({ "account": account, "tab": tab, "posts": posts }))
    }

    pub fn post(&self, post_hash: &str) -> Result<Value, SocialError> {
        if !is_sha256(post_hash) {
            return Err(SocialError::Invalid);
        }
        let guard = self.lock()?;
        if guard.posts.get(post_hash).map(|post| post.deleted).unwrap_or(true) {
            return Err(SocialError::NotFound);
        }
        let post = post_json(&guard, post_hash).ok_or(SocialError::NotFound)?;
        let likes: Vec<&String> = guard
            .likes
            .get(post_hash)
            .map(|set| set.iter().collect())
            .unwrap_or_default();
        let reposts: Vec<&String> = guard
            .reposts
            .get(post_hash)
            .map(|set| set.iter().collect())
            .unwrap_or_default();
        let comments: Vec<Value> = guard
            .comment_order
            .get(post_hash)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| guard.comments.get(id).map(|comment| comment_json(id, comment)))
                    .collect()
            })
            .unwrap_or_default();
        Ok(json!({
            "post": post,
            "likes": likes,
            "reposts": reposts,
            "comments": comments
        }))
    }

    pub fn follows(&self, account: &str) -> Result<Value, SocialError> {
        let account = canonical_account(account)?;
        let guard = self.lock()?;
        let following: Vec<&String> = guard
            .following
            .get(&account)
            .map(|set| set.iter().collect())
            .unwrap_or_default();
        let followers: Vec<&String> = guard
            .followers
            .get(&account)
            .map(|set| set.iter().collect())
            .unwrap_or_default();
        Ok(json!({
            "account": account,
            "following": following,
            "followers": followers
        }))
    }

    pub fn mailbox(&self, account: &str, after: Option<&str>) -> Result<Value, SocialError> {
        let account = canonical_account(account)?;
        let guard = self.lock()?;
        let blocked = guard.blocks.get(&account);
        let visible: Vec<&Mail> = guard
            .mail
            .iter()
            .filter(|mail| mail.to == account)
            .filter(|mail| blocked.map(|set| !set.contains(&mail.from)).unwrap_or(true))
            .collect();
        let start = match after {
            None => visible.len().saturating_sub(MAIL_PAGE),
            Some(hash) => visible
                .iter()
                .position(|mail| mail.mail_hash == hash)
                .map(|index| index + 1)
                .unwrap_or(visible.len()),
        };
        let envelopes: Vec<Value> = visible
            .iter()
            .skip(start)
            .take(MAIL_PAGE)
            .map(|mail| {
                json!({
                    "mail_hash": mail.mail_hash,
                    "from": mail.from,
                    "to": mail.to,
                    "envelope_hash": mail.envelope_hash,
                    "ciphertext": mail.ciphertext,
                    "timestamp": mail.timestamp,
                    "block_hash": mail.block_hash
                })
            })
            .collect();
        Ok(json!({ "account": account, "envelopes": envelopes }))
    }

    /// Posts del perfil. Pausados solo los ve el autor. Borrados no salen. El fijado va primero.
    pub fn profile_posts(
        &self,
        account: &str,
        viewer: &str,
        after: Option<&str>,
    ) -> Result<Value, SocialError> {
        let account = canonical_account(account)?;
        let viewer = canonical_account(viewer)?;
        let guard = self.lock()?;
        let mut pinned = None;
        let mut rest = Vec::new();
        for hash in guard.order.iter().rev() {
            let Some(post) = guard.posts.get(hash) else {
                continue;
            };
            if post.author != account || post.deleted {
                continue;
            }
            if post.paused && viewer != account {
                continue;
            }
            if viewer != account && !visible(&guard, &viewer, post) {
                continue;
            }
            if post.pinned && pinned.is_none() {
                pinned = Some(hash.clone());
            } else {
                rest.push(hash.clone());
            }
        }
        let mut chosen = Vec::new();
        if let Some(hash) = pinned {
            chosen.push(hash);
        }
        chosen.extend(rest);
        let start = match after {
            None => 0,
            Some(hash) => chosen
                .iter()
                .position(|item| item == hash)
                .map(|index| index + 1)
                .unwrap_or(chosen.len()),
        };
        let posts: Vec<Value> = chosen
            .iter()
            .skip(start)
            .take(PAGE)
            .filter_map(|hash| post_json(&guard, hash))
            .collect();
        Ok(json!({ "account": account, "viewer": viewer, "posts": posts }))
    }

    /// Historias vigentes de las cuentas que sigue, y las suyas. Cada vista apaga esa historia.
    pub fn stories(&self, account: &str, now: u64) -> Result<Value, SocialError> {
        let account = canonical_account(account)?;
        let guard = self.lock()?;
        let mut authors = Vec::new();
        authors.push(account.clone());
        if let Some(followed) = guard.following.get(&account) {
            authors.extend(followed.iter().cloned());
        }
        let mut rings = Vec::new();
        for author in authors {
            let mut items = Vec::new();
            for hash in &guard.story_order {
                let Some(story) = guard.stories.get(hash) else {
                    continue;
                };
                if story.author != author || !story_alive(story, now) {
                    continue;
                }
                let viewed = guard
                    .story_views
                    .get(hash)
                    .map(|set| set.contains(&account))
                    .unwrap_or(false);
                items.push(json!({
                    "story_hash": hash,
                    "media_hash": story.media_hash,
                    "text": story.text,
                    "timestamp": story.timestamp,
                    "expires": story.timestamp.saturating_add(STORY_TTL),
                    "viewed": viewed
                }));
            }
            if items.is_empty() {
                continue;
            }
            let seen = items.iter().all(|item| item["viewed"].as_bool() == Some(true));
            let profile = guard.profiles.get(&author);
            rings.push(json!({
                "account": author,
                "name": profile.map(|item| item.name.as_str()).unwrap_or(""),
                "handle": profile.map(|item| item.handle.as_str()).unwrap_or(""),
                "photo_hash": profile.map(|item| item.photo_hash.as_str()).unwrap_or(""),
                "seen": seen,
                "stories": items
            }));
        }
        Ok(json!({ "account": account, "rings": rings }))
    }

    /// Wallets que siguen a esta cuenta. No es la lista de a quién sigue ella.
    pub fn followers(&self, account: &str, after: Option<&str>) -> Result<Value, SocialError> {
        let account = canonical_account(account)?;
        let guard = self.lock()?;
        let mut list: Vec<&String> = guard
            .followers
            .get(&account)
            .map(|set| set.iter().collect())
            .unwrap_or_default();
        list.sort();
        let start = match after {
            None => 0,
            Some(cursor) => list
                .iter()
                .position(|item| item.as_str() == cursor)
                .map(|index| index + 1)
                .unwrap_or(list.len()),
        };
        let followers: Vec<Value> = list
            .iter()
            .skip(start)
            .take(MAIL_PAGE)
            .map(|follower| account_card(&guard, follower))
            .collect();
        Ok(json!({ "account": account, "followers": followers }))
    }

    /// Campana: seguimientos, likes, comentarios y menciones que el nodo ya registró.
    pub fn notices(&self, account: &str, after: Option<&str>) -> Result<Value, SocialError> {
        let account = canonical_account(account)?;
        let guard = self.lock()?;
        let stored = guard.notices.get(&account).map(Vec::as_slice).unwrap_or(&[]);
        let mut chosen: Vec<&Notice> = stored.iter().rev().collect();
        if let Some(cursor) = after {
            let start = chosen
                .iter()
                .position(|item| item.id == cursor)
                .map(|index| index + 1)
                .unwrap_or(chosen.len());
            chosen = chosen.split_off(start);
        }
        let notices: Vec<Value> = chosen
            .iter()
            .take(PAGE)
            .map(|notice| {
                json!({
                    "notice_id": notice.id,
                    "kind": notice.kind,
                    "actor": notice.actor,
                    "actor_name": guard.profiles.get(&notice.actor).map(|item| item.name.as_str()).unwrap_or(""),
                    "actor_handle": guard.profiles.get(&notice.actor).map(|item| item.handle.as_str()).unwrap_or(""),
                    "post_hash": notice.post_hash,
                    "text": notice.text,
                    "timestamp": notice.timestamp
                })
            })
            .collect();
        Ok(json!({ "account": account, "notices": notices }))
    }

    fn ingest(
        &self,
        raw: &[u8],
        block_hash: &str,
        block_height: u64,
        now: u64,
        queue: bool,
    ) -> Result<String, SocialError> {
        let (hash, message) = peek(raw)?;
        let wire = magic_wire(raw)?;
        let mut guard = self.lock()?;
        if guard.seen.contains(&hash) {
            note_anchor(&mut guard, &hash, block_hash, block_height);
            if !block_hash.is_empty() {
                guard.queued.retain(|queued| queued != &hash);
            }
            drop(guard);
            self.save()?;
            return Ok(hash);
        }
        apply_message(&mut guard, &hash, &message, block_hash, block_height, now)?;
        guard.seen.insert(hash.clone());
        guard.wires.insert(hash.clone(), hex(&wire));
        if queue && block_hash.is_empty() {
            guard.queued.push(hash.clone());
        }
        drop(guard);
        self.save()?;
        Ok(hash)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Disk>, SocialError> {
        self.inner.lock().map_err(|_| SocialError::Internal)
    }

    fn save(&self) -> Result<(), SocialError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let guard = self.lock()?;
        let bytes = serde_json::to_vec(&*guard).map_err(|_| SocialError::Internal)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, bytes).map_err(|_| SocialError::Internal)?;
        fs::rename(&tmp, path).map_err(|_| SocialError::Internal)?;
        Ok(())
    }
}

pub fn is_social_payload(raw: &[u8]) -> bool {
    peek(raw).is_ok()
}

pub fn envelope_id(raw: &[u8]) -> Option<String> {
    message_hash(raw)
}

pub fn is_mailbox_frame(raw: &[u8]) -> bool {
    raw.starts_with(MAILBOX_PREFIX)
}

fn peek(raw: &[u8]) -> Result<(String, String), SocialError> {
    let body = raw
        .strip_prefix(SOCIAL_ENVELOPE_PREFIX)
        .unwrap_or(raw);
    if body.len() < 96 {
        return Err(SocialError::Invalid);
    }
    let (sig_bytes, rest) = body.split_at(64);
    let (pk_bytes, message_bytes) = rest.split_at(32);
    let message = std::str::from_utf8(message_bytes).map_err(|_| SocialError::Invalid)?;
    let prefix = message.lines().next().unwrap_or("");
    if !matches!(
        prefix,
        PREFIX_PROFILE
            | PREFIX_CHAT
            | PREFIX_POST
            | PREFIX_FOLLOW
            | PREFIX_BLOCK
            | PREFIX_REACT
            | PREFIX_MAIL
            | PREFIX_POST_STATE
            | PREFIX_STORY
            | PREFIX_STORY_VIEW
    ) {
        return Err(SocialError::Invalid);
    }
    let public_key = PublicKey::from_bytes(pk_bytes).map_err(|_| SocialError::Rejected)?;
    let signature = Signature::from_bytes(sig_bytes).map_err(|_| SocialError::Rejected)?;
    verify(
        &public_key,
        CryptoDomain::AccountIdentity,
        message.as_bytes(),
        &signature,
    )
    .map_err(|_| SocialError::Rejected)?;
    let account = account_of(&public_key);
    let lines = lines_of(message);
    let signer = lines.get(1).copied().unwrap_or("");
    if signer != account {
        return Err(SocialError::Rejected);
    }
    let hash = hex(&rsc_crypto::hash(message.as_bytes()).to_bytes());
    Ok((hash, message.to_string()))
}

fn magic_wire(raw: &[u8]) -> Result<Vec<u8>, SocialError> {
    if raw.starts_with(SOCIAL_ENVELOPE_PREFIX) {
        return Ok(raw.to_vec());
    }
    peek(raw)?;
    let mut wire = SOCIAL_ENVELOPE_PREFIX.to_vec();
    wire.extend_from_slice(raw);
    Ok(wire)
}

fn message_hash(wire: &[u8]) -> Option<String> {
    peek(wire).ok().map(|(hash, _)| hash)
}

fn apply_message(
    state: &mut Disk,
    hash: &str,
    message: &str,
    block_hash: &str,
    block_height: u64,
    now: u64,
) -> Result<(), SocialError> {
    let lines = lines_of(message);
    match lines.first().copied() {
        Some(PREFIX_PROFILE) => apply_profile(state, &lines),
        Some(PREFIX_CHAT) => apply_chat_key(state, &lines),
        Some(PREFIX_POST) => apply_post(state, hash, &lines, block_hash, block_height, now),
        Some(PREFIX_FOLLOW) => apply_follow(state, hash, &lines, now),
        Some(PREFIX_BLOCK) => apply_block(state, &lines),
        Some(PREFIX_REACT) => apply_react(state, hash, &lines, block_hash, now),
        Some(PREFIX_MAIL) => apply_mail(state, hash, &lines, block_hash, now),
        Some(PREFIX_POST_STATE) => apply_post_state(state, &lines),
        Some(PREFIX_STORY) => apply_story(state, hash, &lines, block_hash, now),
        Some(PREFIX_STORY_VIEW) => apply_story_view(state, &lines, now),
        _ => Err(SocialError::Invalid),
    }
}

fn apply_profile(state: &mut Disk, lines: &[&str]) -> Result<(), SocialError> {
    let mut lines = lines.to_vec();
    if lines.len() > 7 && lines.last().copied() == Some("") {
        lines.pop();
    }
    if lines.len() < 7 {
        return Err(SocialError::Invalid);
    }
    let account = canonical_account(lines[1])?;
    let name = limited(lines[2], 1, 64)?;
    let handle = handle_of(lines[3])?;
    let bio = limited(lines[4], 0, 280)?;
    let link = limited(lines[5], 0, 200)?;
    let photo = optional_hash(lines[6])?;
    let highlights = parse_highlights(&lines[7..])?;
    let key = handle.to_ascii_lowercase();
    if let Some(owner) = state.handles.get(&key) {
        if owner != &account {
            return Err(SocialError::Rejected);
        }
    }
    if let Some(previous) = state.profiles.get(&account) {
        if !previous.handle.is_empty() && previous.handle != handle {
            state.handles.remove(&previous.handle.to_ascii_lowercase());
        }
    }
    let chat = state
        .profiles
        .get(&account)
        .map(|profile| profile.chat_public_key.clone())
        .unwrap_or_default();
    state.handles.insert(key, account.clone());
    state.profiles.insert(
        account,
        Profile {
            name,
            handle,
            bio,
            link,
            photo_hash: photo,
            chat_public_key: chat,
            highlights,
        },
    );
    Ok(())
}

fn apply_chat_key(state: &mut Disk, lines: &[&str]) -> Result<(), SocialError> {
    let lines = fixed(lines, 3)?;
    let account = canonical_account(lines[1])?;
    let chat = lines[2].trim();
    if decode_hex(chat).map(|bytes| bytes.len() != 32).unwrap_or(true) {
        return Err(SocialError::Invalid);
    }
    let profile = state.profiles.entry(account).or_insert_with(|| Profile {
        name: String::new(),
        handle: String::new(),
        bio: String::new(),
        link: String::new(),
        photo_hash: String::new(),
        chat_public_key: String::new(),
        highlights: Vec::new(),
    });
    profile.chat_public_key = chat.to_ascii_lowercase();
    Ok(())
}

fn apply_post(
    state: &mut Disk,
    hash: &str,
    lines: &[&str],
    block_hash: &str,
    block_height: u64,
    now: u64,
) -> Result<(), SocialError> {
    if lines.len() < 6 {
        return Err(SocialError::Invalid);
    }
    let author = canonical_account(lines[1])?;
    let media_line = lines[lines.len() - 3];
    let audience = lines[lines.len() - 2];
    let community = lines[lines.len() - 1].trim();
    let text = lines[2..lines.len() - 3].join("\n");
    if text.chars().count() > MAX_TEXT || text.chars().any(|ch| ch != '\n' && ch < ' ') {
        return Err(SocialError::Invalid);
    }
    let media_hashes = parse_media(media_line)?;
    if text.is_empty() && media_hashes.is_empty() {
        return Err(SocialError::Invalid);
    }
    if !matches!(audience, "public" | "followers" | "community") {
        return Err(SocialError::Invalid);
    }
    if audience == "community" && community.is_empty() {
        return Err(SocialError::Invalid);
    }
    if !community.is_empty() && handle_of(community).is_err() {
        return Err(SocialError::Invalid);
    }
    state.posts.insert(
        hash.to_string(),
        Post {
            author: author.clone(),
            text: text.clone(),
            media_hashes,
            audience: audience.to_string(),
            community: community.to_string(),
            timestamp: now,
            block_hash: block_hash.to_string(),
            block_height,
            paused: false,
            deleted: false,
            pinned: false,
        },
    );
    state.order.push(hash.to_string());
    note_mentions(state, hash, &author, &text, hash, now);
    Ok(())
}

fn apply_follow(state: &mut Disk, hash: &str, lines: &[&str], now: u64) -> Result<(), SocialError> {
    let lines = fixed(lines, 4)?;
    let account = canonical_account(lines[1])?;
    let target = canonical_account(lines[2])?;
    if account == target {
        return Err(SocialError::Rejected);
    }
    match lines[3] {
        "follow" => {
            state
                .following
                .entry(account.clone())
                .or_default()
                .insert(target.clone());
            state
                .followers
                .entry(target.clone())
                .or_default()
                .insert(account.clone());
            push_notice(
                state,
                &target,
                Notice {
                    id: format!("follow:{account}:{target}"),
                    kind: "follow".into(),
                    actor: account,
                    post_hash: String::new(),
                    source_hash: hash.to_string(),
                    text: String::new(),
                    timestamp: now,
                },
            );
        }
        "unfollow" => {
            if let Some(set) = state.following.get_mut(&account) {
                set.remove(&target);
            }
            if let Some(set) = state.followers.get_mut(&target) {
                set.remove(&account);
            }
            drop_notice(state, &target, &format!("follow:{account}:{target}"));
        }
        _ => return Err(SocialError::Invalid),
    }
    Ok(())
}

fn apply_block(state: &mut Disk, lines: &[&str]) -> Result<(), SocialError> {
    let lines = fixed(lines, 4)?;
    let account = canonical_account(lines[1])?;
    let target = canonical_account(lines[2])?;
    if account == target {
        return Err(SocialError::Rejected);
    }
    match lines[3] {
        "block" => {
            state.blocks.entry(account).or_default().insert(target);
        }
        "unblock" => {
            if let Some(set) = state.blocks.get_mut(&account) {
                set.remove(&target);
            }
        }
        _ => return Err(SocialError::Invalid),
    }
    Ok(())
}

fn apply_react(
    state: &mut Disk,
    hash: &str,
    lines: &[&str],
    block_hash: &str,
    now: u64,
) -> Result<(), SocialError> {
    let lines = fixed(lines, 6)?;
    let account = canonical_account(lines[1])?;
    let post_hash = lines[2];
    let author = {
        let post = state.posts.get(post_hash).ok_or(SocialError::Rejected)?;
        if !is_sha256(post_hash) || post.deleted {
            return Err(SocialError::Rejected);
        }
        post.author.clone()
    };
    match lines[3] {
        "like" => {
            state
                .likes
                .entry(post_hash.to_string())
                .or_default()
                .insert(account.clone());
            push_notice(
                state,
                &author,
                Notice {
                    id: format!("like:{account}:{post_hash}"),
                    kind: "like".into(),
                    actor: account,
                    post_hash: post_hash.to_string(),
                    source_hash: hash.to_string(),
                    text: String::new(),
                    timestamp: now,
                },
            );
        }
        "unlike" => {
            let set = state.likes.entry(post_hash.to_string()).or_default();
            if !set.remove(&account) {
                return Err(SocialError::Rejected);
            }
            drop_notice(state, &author, &format!("like:{account}:{post_hash}"));
        }
        "repost" => {
            state
                .reposts
                .entry(post_hash.to_string())
                .or_default()
                .insert(account);
        }
        "unrepost" => {
            let set = state.reposts.entry(post_hash.to_string()).or_default();
            if !set.remove(&account) {
                return Err(SocialError::Rejected);
            }
        }
        "view" => {
            state.views.entry(post_hash.to_string()).or_default().insert(account);
        }
        "comment" => {
            let text = lines[4].trim();
            if text.is_empty() || text.chars().count() > 500 {
                return Err(SocialError::Invalid);
            }
            let nonce = lines[5].trim();
            if nonce.len() < 1 || nonce.len() > 64 || !nonce.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return Err(SocialError::Invalid);
            }
            state.comments.insert(
                hash.to_string(),
                Comment {
                    author: account.clone(),
                    post_hash: post_hash.to_string(),
                    text: text.to_string(),
                    timestamp: now,
                    block_hash: block_hash.to_string(),
                },
            );
            state
                .comment_order
                .entry(post_hash.to_string())
                .or_default()
                .push(hash.to_string());
            push_notice(
                state,
                &author,
                Notice {
                    id: hash.to_string(),
                    kind: "comment".into(),
                    actor: account.clone(),
                    post_hash: post_hash.to_string(),
                    source_hash: hash.to_string(),
                    text: text.to_string(),
                    timestamp: now,
                },
            );
            note_mentions(state, hash, &account, text, post_hash, now);
        }
        "delete_comment" => {
            if !lines[4].is_empty() {
                return Err(SocialError::Invalid);
            }
            let comment_hash = lines[5].trim();
            let comment = state
                .comments
                .get(comment_hash)
                .ok_or(SocialError::Rejected)?;
            if comment.author != account || comment.post_hash != post_hash {
                return Err(SocialError::Rejected);
            }
            state.comments.remove(comment_hash);
            if let Some(order) = state.comment_order.get_mut(post_hash) {
                order.retain(|id| id != comment_hash);
            }
            forget_source(state, comment_hash);
        }
        _ => return Err(SocialError::Invalid),
    }
    Ok(())
}

fn apply_mail(
    state: &mut Disk,
    hash: &str,
    lines: &[&str],
    block_hash: &str,
    now: u64,
) -> Result<(), SocialError> {
    let lines = fixed(lines, 4)?;
    let from = canonical_account(lines[1])?;
    let to = canonical_account(lines[2])?;
    if from == to {
        return Err(SocialError::Rejected);
    }
    let envelope_hash = lines[3].trim().to_ascii_lowercase();
    if !is_sha256(&envelope_hash) {
        return Err(SocialError::Invalid);
    }
    if state
        .blocks
        .get(&to)
        .map(|set| set.contains(&from))
        .unwrap_or(false)
    {
        return Err(SocialError::Rejected);
    }
    let ciphertext = state
        .pending_cipher
        .get(&envelope_hash)
        .cloned()
        .unwrap_or_default();
    state.mail.push(Mail {
        mail_hash: hash.to_string(),
        from,
        to,
        envelope_hash,
        ciphertext,
        timestamp: now,
        block_hash: block_hash.to_string(),
    });
    Ok(())
}

fn note_anchor(state: &mut Disk, hash: &str, block_hash: &str, block_height: u64) {
    if block_hash.is_empty() {
        return;
    }
    if let Some(post) = state.posts.get_mut(hash) {
        post.block_hash = block_hash.to_string();
        post.block_height = block_height;
    }
    if let Some(comment) = state.comments.get_mut(hash) {
        comment.block_hash = block_hash.to_string();
    }
    if let Some(mail) = state.mail.iter_mut().find(|mail| mail.mail_hash == hash) {
        mail.block_hash = block_hash.to_string();
    }
    if let Some(story) = state.stories.get_mut(hash) {
        story.block_hash = block_hash.to_string();
    }
}

fn profile_json(state: &Disk, account: &str) -> Value {
    let profile = state.profiles.get(account);
    json!({
        "account": account,
        "name": profile.map(|item| item.name.as_str()).unwrap_or(""),
        "handle": profile.map(|item| item.handle.as_str()).unwrap_or(""),
        "bio": profile.map(|item| item.bio.as_str()).unwrap_or(""),
        "link": profile.map(|item| item.link.as_str()).unwrap_or(""),
        "photo_hash": profile.map(|item| item.photo_hash.as_str()).unwrap_or(""),
        "highlights": profile.map(|item| highlight_json(&item.highlights)).unwrap_or_else(|| json!([])),
        "chat_public_key": profile.map(|item| item.chat_public_key.as_str()).unwrap_or(""),
        "followers": state.followers.get(account).map(|set| set.len()).unwrap_or(0),
        "following": state.following.get(account).map(|set| set.len()).unwrap_or(0)
    })
}

fn post_json(state: &Disk, hash: &str) -> Option<Value> {
    let post = state.posts.get(hash)?;
    let author = state.profiles.get(&post.author);
    Some(json!({
        "post_hash": hash,
        "author": post.author,
        "author_name": author.map(|item| item.name.as_str()).unwrap_or(""),
        "author_handle": author.map(|item| item.handle.as_str()).unwrap_or(""),
        "author_photo": author.map(|item| item.photo_hash.as_str()).unwrap_or(""),
        "text": post.text,
        "media_hashes": post.media_hashes,
        "audience": post.audience,
        "community": post.community,
        "timestamp": post.timestamp,
        "block_hash": post.block_hash,
        "likes": state.likes.get(hash).map(|set| set.len()).unwrap_or(0),
        "comments": state.comment_order.get(hash).map(|ids| ids.len()).unwrap_or(0),
        "reposts": state.reposts.get(hash).map(|set| set.len()).unwrap_or(0),
        "views": state.views.get(hash).map(|set| set.len()).unwrap_or(0),
        "paused": post.paused,
        "pinned": post.pinned
    }))
}

fn comment_json(hash: &str, comment: &Comment) -> Value {
    json!({
        "comment_hash": hash,
        "author": comment.author,
        "post_hash": comment.post_hash,
        "text": comment.text,
        "timestamp": comment.timestamp,
        "block_hash": comment.block_hash
    })
}

fn apply_post_state(state: &mut Disk, lines: &[&str]) -> Result<(), SocialError> {
    let lines = fixed(lines, 4)?;
    let account = canonical_account(lines[1])?;
    let post_hash = lines[2];
    if !is_sha256(post_hash) {
        return Err(SocialError::Invalid);
    }
    {
        let post = state.posts.get(post_hash).ok_or(SocialError::Rejected)?;
        if post.author != account || post.deleted {
            return Err(SocialError::Rejected);
        }
    }
    match lines[3] {
        "pause" => state.posts.get_mut(post_hash).unwrap().paused = true,
        "resume" => state.posts.get_mut(post_hash).unwrap().paused = false,
        "delete" => {
            {
                let post = state.posts.get_mut(post_hash).unwrap();
                post.deleted = true;
                post.paused = false;
                post.pinned = false;
            }
            forget_post(state, post_hash);
        }
        "pin" => {
            for post in state.posts.values_mut() {
                if post.author == account {
                    post.pinned = false;
                }
            }
            state.posts.get_mut(post_hash).unwrap().pinned = true;
        }
        _ => return Err(SocialError::Invalid),
    }
    Ok(())
}

fn apply_story(
    state: &mut Disk,
    hash: &str,
    lines: &[&str],
    block_hash: &str,
    now: u64,
) -> Result<(), SocialError> {
    let lines = fixed(lines, 5)?;
    let author = canonical_account(lines[1])?;
    let media = lines[2].trim().to_ascii_lowercase();
    if !is_sha256(&media) {
        return Err(SocialError::Invalid);
    }
    let text = limited(lines[3], 0, 500)?;
    let timestamp: u64 = lines[4].trim().parse().map_err(|_| SocialError::Invalid)?;
    if timestamp > now.saturating_add(CLOCK_SKEW) || now > timestamp.saturating_add(CLOCK_SKEW) {
        return Err(SocialError::Rejected);
    }
    state.story_order.push(hash.to_string());
    state.stories.insert(
        hash.to_string(),
        Story {
            author,
            media_hash: media,
            text,
            timestamp,
            block_hash: block_hash.to_string(),
        },
    );
    Ok(())
}

fn apply_story_view(state: &mut Disk, lines: &[&str], now: u64) -> Result<(), SocialError> {
    let lines = fixed(lines, 3)?;
    let account = canonical_account(lines[1])?;
    let story_hash = lines[2].trim().to_ascii_lowercase();
    if !is_sha256(&story_hash) {
        return Err(SocialError::Invalid);
    }
    let story = state.stories.get(&story_hash).ok_or(SocialError::Rejected)?;
    if !story_alive(story, now) {
        return Err(SocialError::Rejected);
    }
    state
        .story_views
        .entry(story_hash)
        .or_default()
        .insert(account);
    Ok(())
}

fn story_alive(story: &Story, now: u64) -> bool {
    now < story.timestamp.saturating_add(STORY_TTL)
}

fn parse_highlights(lines: &[&str]) -> Result<Vec<Highlight>, SocialError> {
    if lines.len() > 20 {
        return Err(SocialError::Invalid);
    }
    let mut highlights = Vec::new();
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            return Err(SocialError::Invalid);
        }
        let (title, cover) = match line.split_once('|') {
            Some((title, cover)) => (title, cover),
            None => (line, ""),
        };
        highlights.push(Highlight {
            title: limited(title, 1, 40)?,
            cover_hash: optional_hash(cover)?,
        });
    }
    Ok(highlights)
}

fn highlight_json(highlights: &[Highlight]) -> Value {
    json!(highlights
        .iter()
        .map(|item| json!({ "title": item.title, "cover_hash": item.cover_hash }))
        .collect::<Vec<_>>())
}

fn account_card(state: &Disk, account: &str) -> Value {
    let profile = state.profiles.get(account);
    json!({
        "account": account,
        "name": profile.map(|item| item.name.as_str()).unwrap_or(""),
        "handle": profile.map(|item| item.handle.as_str()).unwrap_or(""),
        "photo_hash": profile.map(|item| item.photo_hash.as_str()).unwrap_or("")
    })
}

fn push_notice(state: &mut Disk, recipient: &str, notice: Notice) {
    if notice.actor == recipient {
        return;
    }
    let list = state.notices.entry(recipient.to_string()).or_default();
    if let Some(existing) = list.iter_mut().find(|item| item.id == notice.id) {
        *existing = notice;
    } else {
        list.push(notice);
    }
}

fn drop_notice(state: &mut Disk, recipient: &str, id: &str) {
    if let Some(list) = state.notices.get_mut(recipient) {
        list.retain(|item| item.id != id);
    }
}

fn forget_source(state: &mut Disk, source: &str) {
    for list in state.notices.values_mut() {
        list.retain(|item| item.source_hash != source && item.id != source);
    }
}

fn forget_post(state: &mut Disk, post_hash: &str) {
    for list in state.notices.values_mut() {
        list.retain(|item| item.post_hash != post_hash);
    }
}

fn note_mentions(state: &mut Disk, source: &str, writer: &str, text: &str, post_hash: &str, now: u64) {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut seen = BTreeSet::new();
    while index < bytes.len() {
        if bytes[index] != b'@' {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        if end - start >= 3 {
            let handle = text[start..end].to_ascii_lowercase();
            if let Some(account) = state.handles.get(&handle).cloned() {
                if account != writer && seen.insert(account.clone()) {
                    push_notice(
                        state,
                        &account,
                        Notice {
                            id: format!("mention:{source}:{account}"),
                            kind: "mention".into(),
                            actor: writer.to_string(),
                            post_hash: post_hash.to_string(),
                            source_hash: source.to_string(),
                            text: text.chars().take(140).collect(),
                            timestamp: now,
                        },
                    );
                }
            }
        }
        index = end;
    }
}

fn visible(state: &Disk, viewer: &str, post: &Post) -> bool {
    let blocked = state
        .blocks
        .get(viewer)
        .map(|set| set.contains(&post.author))
        .unwrap_or(false);
    let blocked_by = state
        .blocks
        .get(&post.author)
        .map(|set| set.contains(viewer))
        .unwrap_or(false);
    !blocked && !blocked_by
}

fn lines_of(message: &str) -> Vec<&str> {
    message.split('\n').collect()
}

fn fixed<'a>(lines: &[&'a str], count: usize) -> Result<Vec<&'a str>, SocialError> {
    let mut lines = lines.to_vec();
    if lines.len() == count + 1 && lines.last() == Some(&"") {
        lines.pop();
    }
    if lines.len() != count {
        return Err(SocialError::Invalid);
    }
    Ok(lines)
}

fn canonical_account(raw: &str) -> Result<String, SocialError> {
    let account = raw.trim().to_ascii_lowercase();
    let Some(hex_id) = account.strip_prefix("rsc") else {
        return Err(SocialError::Invalid);
    };
    if hex_id.len() != 64 || !hex_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SocialError::Invalid);
    }
    Ok(account)
}

fn account_of(public_key: &PublicKey) -> String {
    let id = derive_account_id(&public_key.key_id());
    format!("rsc{}", hex(id.as_bytes()))
}

fn handle_of(raw: &str) -> Result<String, SocialError> {
    let handle = raw.trim();
    let len = handle.chars().count();
    if !(3..=32).contains(&len) || !handle.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(SocialError::Invalid);
    }
    Ok(handle.to_string())
}

fn limited(raw: &str, min: usize, max: usize) -> Result<String, SocialError> {
    let text = raw.trim();
    let len = text.chars().count();
    if len < min || len > max || text.chars().any(|ch| ch < ' ') {
        return Err(SocialError::Invalid);
    }
    Ok(text.to_string())
}

fn optional_hash(raw: &str) -> Result<String, SocialError> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    if !is_sha256(text) {
        return Err(SocialError::Invalid);
    }
    Ok(text.to_ascii_lowercase())
}

fn parse_media(raw: &str) -> Result<Vec<String>, SocialError> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in text.split(',') {
        let hash = part.trim();
        if !is_sha256(hash) || out.len() == 4 {
            return Err(SocialError::Invalid);
        }
        out.push(hash.to_ascii_lowercase());
    }
    Ok(out)
}

fn is_sha256(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn same_str(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(input: &str) -> Option<Vec<u8>> {
    let text = input.trim().trim_start_matches("0x");
    if text.len() % 2 != 0 || text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    let mut index = 0;
    while index < bytes.len() {
        let high = hex_val(bytes[index])?;
        let low = hex_val(bytes[index + 1])?;
        out.push((high << 4) | low);
        index += 2;
    }
    Some(out)
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_b64(input: &str) -> Result<Vec<u8>, SocialError> {
    let text = input.trim();
    if text.is_empty() || text.len() % 4 != 0 {
        return Err(SocialError::Invalid);
    }
    fn val(byte: u8) -> Result<u8, SocialError> {
        match byte {
            b'A'..=b'Z' => Ok(byte - b'A'),
            b'a'..=b'z' => Ok(byte - b'a' + 26),
            b'0'..=b'9' => Ok(byte - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(SocialError::Invalid),
        }
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut index = 0;
    while index < bytes.len() {
        let pad = bytes[index + 2] == b'=' || bytes[index + 3] == b'=';
        let a = val(bytes[index])?;
        let b = val(bytes[index + 1])?;
        let c = if bytes[index + 2] == b'=' {
            0
        } else {
            val(bytes[index + 2])?
        };
        let d = if bytes[index + 3] == b'=' {
            0
        } else {
            val(bytes[index + 3])?
        };
        out.push((a << 2) | (b >> 4));
        if bytes[index + 2] != b'=' {
            out.push((b << 4) | (c >> 2));
        }
        if bytes[index + 3] != b'=' {
            out.push((c << 6) | d);
        }
        if pad && index + 4 != bytes.len() {
            return Err(SocialError::Invalid);
        }
        index += 4;
    }
    Ok(out)
}

pub fn bytes_from_b64(data: &str) -> Result<Vec<u8>, SocialError> {
    decode_b64(data)
}

pub fn encode_b64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut index = 0;
    while index + 3 <= bytes.len() {
        let n = ((bytes[index] as u32) << 16) | ((bytes[index + 1] as u32) << 8) | bytes[index + 2] as u32;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        index += 3;
    }
    if index < bytes.len() {
        let left = bytes.len() - index;
        let n = if left == 1 {
            (bytes[index] as u32) << 16
        } else {
            ((bytes[index] as u32) << 16) | ((bytes[index + 1] as u32) << 8)
        };
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if left == 2 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
            out.push('=');
        } else {
            out.push('=');
            out.push('=');
        }
    }
    out
}

/// Firma un mensaje social. El resultado es el hex que va en `signed_transaction`.
pub fn sign_message(signing_key: &[u8; 32], message: &str) -> Result<Vec<u8>, SocialError> {
    let key = PrivateKey::from_bytes(signing_key).map_err(|_| SocialError::Invalid)?;
    let signature = sign(&key, CryptoDomain::AccountIdentity, message.as_bytes())
        .map_err(|_| SocialError::Invalid)?;
    let mut raw = Vec::with_capacity(96 + message.len());
    raw.extend_from_slice(&signature.to_bytes());
    raw.extend_from_slice(&key.public_key().to_bytes());
    raw.extend_from_slice(message.as_bytes());
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wallet() -> (PrivateKey, String) {
        let key = PrivateKey::from_bytes(&[0x11; 32]).unwrap();
        let account = account_of(&key.public_key());
        (key, account)
    }

    fn other() -> (PrivateKey, String) {
        let key = PrivateKey::from_bytes(&[0x22; 32]).unwrap();
        let account = account_of(&key.public_key());
        (key, account)
    }

    fn signed(key: &PrivateKey, message: &str) -> Vec<u8> {
        sign_message(&key.to_bytes(), message).unwrap()
    }

    #[test]
    fn profile_post_like_and_view_count_unique_wallets() {
        let book = SocialBook::memory();
        let (alice, alice_id) = wallet();
        let (bob, bob_id) = other();
        let profile = format!("{PREFIX_PROFILE}\n{alice_id}\nAlice\nalice_r\nola\n\n");
        book.apply_local(&signed(&alice, &profile), 10).unwrap();
        let seen = book.profile_by_handle("Alice_R").unwrap();
        assert_eq!(seen["account"].as_str(), Some(alice_id.as_str()));
        assert_eq!(seen["name"].as_str(), Some("Alice"));

        let post = format!("{PREFIX_POST}\n{alice_id}\nhola\n\npublic\n");
        let post_hash = book.apply_local(&signed(&alice, &post), 11).unwrap();
        let like = format!("{PREFIX_REACT}\n{bob_id}\n{post_hash}\nlike\n\n");
        book.apply_local(&signed(&bob, &like), 12).unwrap();
        book.apply_local(&signed(&bob, &like), 13).unwrap();
        let view = format!("{PREFIX_REACT}\n{bob_id}\n{post_hash}\nview\n\n");
        book.apply_local(&signed(&bob, &view), 14).unwrap();
        book.apply_local(&signed(&bob, &view), 15).unwrap();
        let body = book.post(&post_hash).unwrap();
        assert_eq!(body["post"]["likes"].as_u64(), Some(1));
        assert_eq!(body["post"]["views"].as_u64(), Some(1));
        let unlike = format!("{PREFIX_REACT}\n{bob_id}\n{post_hash}\nunlike\n\n");
        book.apply_local(&signed(&bob, &unlike), 16).unwrap();
        assert_eq!(book.post(&post_hash).unwrap()["post"]["likes"].as_u64(), Some(0));

        let comment = format!("{PREFIX_REACT}\n{bob_id}\n{post_hash}\ncomment\nbuen post\nc1");
        let comment_hash = book.apply_local(&signed(&bob, &comment), 17).unwrap();
        assert_eq!(book.post(&post_hash).unwrap()["post"]["comments"].as_u64(), Some(1));
        let delete = format!("{PREFIX_REACT}\n{alice_id}\n{post_hash}\ndelete_comment\n\n{comment_hash}");
        assert!(book.apply_local(&signed(&alice, &delete), 18).is_err());
        let delete = format!("{PREFIX_REACT}\n{bob_id}\n{post_hash}\ndelete_comment\n\n{comment_hash}");
        book.apply_local(&signed(&bob, &delete), 19).unwrap();
        assert_eq!(book.post(&post_hash).unwrap()["post"]["comments"].as_u64(), Some(0));

        let foreign = format!("{PREFIX_POST}\n{alice_id}\nno\n\npublic\n");
        assert!(book.apply_local(&signed(&bob, &foreign), 20).is_err());
    }

    #[test]
    fn duplicate_handle_is_rejected_and_mail_stays_ciphertext() {
        let book = SocialBook::memory();
        let (alice, alice_id) = wallet();
        let (bob, bob_id) = other();
        let first = format!("{PREFIX_PROFILE}\n{alice_id}\nAlice\nsteeve\n\n\n");
        book.apply_local(&signed(&alice, &first), 1).unwrap();
        let clash = format!("{PREFIX_PROFILE}\n{bob_id}\nBob\nSteeve\n\n\n");
        assert!(matches!(
            book.apply_local(&signed(&bob, &clash), 2),
            Err(SocialError::Rejected)
        ));

        let plain = b"hola secreto";
        let digest = hex(&rsc_crypto::hash(plain).to_bytes());
        let mail = format!("{PREFIX_MAIL}\n{alice_id}\n{bob_id}\n{digest}");
        let raw = signed(&alice, &mail);
        let wrong = book.put_mail(&raw, &encode_b64(b"otro"), 3);
        assert!(wrong.is_err());
        assert!(book.mailbox(&bob_id, None).unwrap()["envelopes"]
            .as_array()
            .unwrap()
            .is_empty());
        book.put_mail(&raw, &encode_b64(plain), 4).unwrap();
        let box_json = book.mailbox(&bob_id, None).unwrap();
        let envelope = &box_json["envelopes"][0];
        assert_eq!(envelope["ciphertext"].as_str(), Some(encode_b64(plain).as_str()));
        assert_eq!(envelope["envelope_hash"].as_str(), Some(digest.as_str()));
        let wire = book.queued_wires().pop().unwrap();
        let text = String::from_utf8(wire[SOCIAL_ENVELOPE_PREFIX.len() + 96..].to_vec()).unwrap();
        assert!(!text.contains("hola secreto"));

        let block = format!("{PREFIX_BLOCK}\n{bob_id}\n{alice_id}\nblock");
        book.apply_local(&signed(&bob, &block), 5).unwrap();
        let other_plain = b"otro secreto";
        let other_digest = hex(&rsc_crypto::hash(other_plain).to_bytes());
        let again = format!("{PREFIX_MAIL}\n{alice_id}\n{bob_id}\n{other_digest}");
        assert!(book
            .put_mail(&signed(&alice, &again), &encode_b64(other_plain), 6)
            .is_err());
    }

    #[test]
    fn feed_respects_audience_and_follow() {
        let book = SocialBook::memory();
        let (alice, alice_id) = wallet();
        let (bob, bob_id) = other();
        let public = format!("{PREFIX_POST}\n{alice_id}\npublico\n\npublic\n");
        let hidden = format!("{PREFIX_POST}\n{alice_id}\nsolo\n\nfollowers\n");
        book.apply_local(&signed(&alice, &public), 1).unwrap();
        book.apply_local(&signed(&alice, &hidden), 2).unwrap();
        let for_bob = book.feed(&bob_id, "for_you", None).unwrap();
        assert_eq!(for_bob["posts"].as_array().unwrap().len(), 1usize);
        let follow = format!("{PREFIX_FOLLOW}\n{bob_id}\n{alice_id}\nfollow");
        book.apply_local(&signed(&bob, &follow), 3).unwrap();
        let following = book.feed(&bob_id, "following", None).unwrap();
        assert_eq!(following["posts"].as_array().unwrap().len(), 2usize);
        let follows = book.follows(&alice_id).unwrap();
        assert_eq!(follows["followers"][0].as_str(), Some(bob_id.as_str()));
    }

    #[test]
    fn pause_stories_highlights_followers_and_notices() {
        let book = SocialBook::memory();
        let (alice, alice_id) = wallet();
        let (bob, bob_id) = other();
        let carol = PrivateKey::from_bytes(&[0x33; 32]).unwrap();
        let carol_id = account_of(&carol.public_key());
        let now = 1_700_000_000u64;
        let cover = "ab".repeat(32);

        let profile = format!(
            "{PREFIX_PROFILE}\n{alice_id}\nAlice\nalice_r\nola\n\n\nViajes|{cover}\nCasa"
        );
        book.apply_local(&signed(&alice, &profile), now).unwrap();
        let highlights = book.profile(&alice_id).unwrap()["highlights"].clone();
        assert_eq!(highlights[0]["title"].as_str(), Some("Viajes"));
        assert_eq!(highlights[0]["cover_hash"].as_str(), Some(cover.as_str()));
        assert_eq!(highlights[1]["title"].as_str(), Some("Casa"));
        let cleared = format!("{PREFIX_PROFILE}\n{alice_id}\nAlice\nalice_r\nola\n\n");
        book.apply_local(&signed(&alice, &cleared), now).unwrap();
        assert!(book.profile(&alice_id).unwrap()["highlights"]
            .as_array()
            .unwrap()
            .is_empty());
        let restored = format!(
            "{PREFIX_PROFILE}\n{alice_id}\nAlice\nalice_r\nhola\n\n\nViajes|{cover}\nCasa"
        );
        book.apply_local(&signed(&alice, &restored), now).unwrap();
        let bob_profile = format!("{PREFIX_PROFILE}\n{bob_id}\nBob\nbob_r\n\n\n");
        book.apply_local(&signed(&bob, &bob_profile), now).unwrap();

        let older = format!("{PREFIX_POST}\n{alice_id}\nviejo\n\npublic\n");
        let newer = format!("{PREFIX_POST}\n{alice_id}\nhola @bob_r\n\npublic\n");
        let older_hash = book.apply_local(&signed(&alice, &older), now).unwrap();
        let newer_hash = book.apply_local(&signed(&alice, &newer), now + 1).unwrap();
        assert!(book.notices(&bob_id, None).unwrap()["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "mention" && item["post_hash"] == newer_hash));
        let pause = format!("{PREFIX_POST_STATE}\n{alice_id}\n{newer_hash}\npause");
        book.apply_local(&signed(&alice, &pause), now + 2).unwrap();
        assert!(book
            .feed(&bob_id, "for_you", None)
            .unwrap()["posts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|post| post["post_hash"] != newer_hash));
        let own = book.profile_posts(&alice_id, &alice_id, None).unwrap();
        let paused = own["posts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|post| post["post_hash"] == newer_hash)
            .unwrap();
        assert_eq!(paused["paused"].as_bool(), Some(true));
        assert!(book
            .profile_posts(&alice_id, &bob_id, None)
            .unwrap()["posts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|post| post["post_hash"] != newer_hash));
        let foreign = format!("{PREFIX_POST_STATE}\n{carol_id}\n{older_hash}\npause");
        assert!(book.apply_local(&signed(&carol, &foreign), now + 3).is_err());
        let resume = format!("{PREFIX_POST_STATE}\n{alice_id}\n{newer_hash}\nresume");
        book.apply_local(&signed(&alice, &resume), now + 4).unwrap();
        let pin = format!("{PREFIX_POST_STATE}\n{alice_id}\n{older_hash}\npin");
        book.apply_local(&signed(&alice, &pin), now + 5).unwrap();
        let listed = book.profile_posts(&alice_id, &bob_id, None).unwrap();
        assert_eq!(listed["posts"][0]["post_hash"].as_str(), Some(older_hash.as_str()));
        assert_eq!(listed["posts"][0]["pinned"].as_bool(), Some(true));
        let delete = format!("{PREFIX_POST_STATE}\n{alice_id}\n{newer_hash}\ndelete");
        book.apply_local(&signed(&alice, &delete), now + 6).unwrap();
        assert!(book.post(&newer_hash).is_err());
        assert!(book.notices(&bob_id, None).unwrap()["notices"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["post_hash"] != newer_hash));
        assert!(book
            .profile_posts(&alice_id, &alice_id, None)
            .unwrap()["posts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|post| post["post_hash"] != newer_hash));

        let media = "cd".repeat(32);
        let story = format!("{PREFIX_STORY}\n{alice_id}\n{media}\nhola\n{now}");
        let story_hash = book.apply_local(&signed(&alice, &story), now).unwrap();
        let follow = format!("{PREFIX_FOLLOW}\n{bob_id}\n{alice_id}\nfollow");
        book.apply_local(&signed(&bob, &follow), now).unwrap();
        let rings = book.stories(&bob_id, now).unwrap();
        assert_eq!(rings["rings"][0]["account"].as_str(), Some(alice_id.as_str()));
        assert_eq!(rings["rings"][0]["seen"].as_bool(), Some(false));
        let view = format!("{PREFIX_STORY_VIEW}\n{bob_id}\n{story_hash}");
        book.apply_local(&signed(&bob, &view), now).unwrap();
        book.apply_local(&signed(&bob, &view), now).unwrap();
        let seen = book.stories(&bob_id, now).unwrap();
        assert_eq!(seen["rings"][0]["seen"].as_bool(), Some(true));
        assert_eq!(seen["rings"][0]["stories"][0]["viewed"].as_bool(), Some(true));
        assert!(book.stories(&bob_id, now + STORY_TTL).unwrap()["rings"]
            .as_array()
            .unwrap()
            .is_empty());
        let late = format!("{PREFIX_STORY_VIEW}\n{carol_id}\n{story_hash}");
        assert!(book
            .apply_local(&signed(&carol, &late), now + STORY_TTL)
            .is_err());

        let followers = book.followers(&alice_id, None).unwrap();
        assert_eq!(followers["followers"][0]["account"].as_str(), Some(bob_id.as_str()));
        assert_eq!(followers["followers"][0]["handle"].as_str(), Some("bob_r"));
        let alice_notices = book.notices(&alice_id, None).unwrap();
        assert!(alice_notices["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "follow" && item["actor"] == bob_id));
        let like = format!("{PREFIX_REACT}\n{bob_id}\n{older_hash}\nlike\n\n");
        book.apply_local(&signed(&bob, &like), now + 7).unwrap();
        let comment = format!("{PREFIX_REACT}\n{bob_id}\n{older_hash}\ncomment\nveo @alice_r\nc9");
        let comment_hash = book.apply_local(&signed(&bob, &comment), now + 8).unwrap();
        let bell = book.notices(&alice_id, None).unwrap();
        let kinds: Vec<&str> = bell["notices"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"like"));
        assert!(kinds.contains(&"comment"));
        assert!(kinds.contains(&"mention"));
        let unlike = format!("{PREFIX_REACT}\n{bob_id}\n{older_hash}\nunlike\n\n");
        book.apply_local(&signed(&bob, &unlike), now + 9).unwrap();
        assert!(book.notices(&alice_id, None).unwrap()["notices"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["kind"] != "like"));
        let drop = format!("{PREFIX_REACT}\n{bob_id}\n{older_hash}\ndelete_comment\n\n{comment_hash}");
        book.apply_local(&signed(&bob, &drop), now + 10).unwrap();
        let bell = book.notices(&alice_id, None).unwrap();
        let left: Vec<&str> = bell["notices"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["kind"].as_str())
            .collect();
        assert_eq!(left, vec!["follow"]);
    }
}
