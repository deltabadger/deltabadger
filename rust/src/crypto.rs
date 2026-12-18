//! ActiveRecord::Encryption as this app configures it (its encryption initializer,
//! load_defaults 8.1): keys from the env pair or derived from secret_key_base, PBKDF2-SHA256 key, AES-256-GCM.
use aes_gcm::{aead::{Aead, KeyInit}, Aes256Gcm, Nonce};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

pub const PRIMARY_KEY_VAR: &str = "ACTIVE_RECORD_ENCRYPTION_PRIMARY_KEY";
pub const SALT_VAR: &str = "ACTIVE_RECORD_ENCRYPTION_KEY_DERIVATION_SALT";
pub const EXTERNAL_MARKER_VAR: &str = "ACTIVE_RECORD_ENCRYPTION_KEYS_EXTERNAL";
const COMPRESSION_THRESHOLD: usize = 140;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptionKeys {
    pub primary_key: String,
    pub key_derivation_salt: String,
}

#[derive(Debug)]
pub enum KeyConfigError {
    Partial { missing: &'static str },
    ExternalMarkerWithoutKeys,
}

#[derive(Debug)]
pub enum DecryptError {
    /// A well-formed envelope this key cannot open. 2.x would hand back the ciphertext here; we refuse.
    Unreadable,
    Malformed(String),
}

fn present(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name).filter(|v| !v.trim().is_empty())
}

impl EncryptionKeys {
    /// Mirrors EncryptionKeys.validate! / primary_key / key_derivation_salt in the initializer.
    pub fn resolve(env: &dyn Fn(&str) -> Option<String>, secret_key_base: &str) -> Result<Self, KeyConfigError> {
        let (primary, salt) = (present(env, PRIMARY_KEY_VAR), present(env, SALT_VAR));
        if present(env, EXTERNAL_MARKER_VAR).is_some() && (primary.is_none() || salt.is_none()) {
            return Err(KeyConfigError::ExternalMarkerWithoutKeys);
        }
        match (primary, salt) {
            (Some(p), Some(s)) => Ok(Self { primary_key: p, key_derivation_salt: s }),
            (Some(_), None) => Err(KeyConfigError::Partial { missing: SALT_VAR }),
            (None, Some(_)) => Err(KeyConfigError::Partial { missing: PRIMARY_KEY_VAR }),
            (None, None) => Ok(Self {
                primary_key: hex::encode(Sha256::digest(format!("{secret_key_base}-ar-encryption-primary"))),
                key_derivation_salt: hex::encode(Sha256::digest(format!("{secret_key_base}-ar-encryption-salt"))),
            }),
        }
    }
}

#[derive(Clone)]
pub struct Cipher {
    aead: Aes256Gcm,
    /// `digest`'s key: derived from the encryption key, never the key itself.
    mac: [u8; 32],
}

impl Cipher {
    /// ActiveSupport::KeyGenerator.new(primary_key, hash_digest_class: SHA256).generate_key(salt, 32).
    /// 65,536 PBKDF2 rounds: call it at startup only, before a runtime runs, never on the runtime thread (`serve` runs
    /// the engine and the web on one thread). Its callers: `main.rs`'s `open_install` and `web::App::new`.
    /// Derived once per process and keys, as 2.x's CachingKeyGenerator does: a process that builds many Apps (the
    /// page-parity grid builds one per scenario) pays for the rounds once.
    pub fn new(keys: &EncryptionKeys) -> Self {
        static DERIVED: std::sync::Mutex<Vec<(String, String, [u8; 32])>> = std::sync::Mutex::new(Vec::new());
        let mut derived = DERIVED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = match derived.iter().find(|(primary, salt, _)| *primary == keys.primary_key && *salt == keys.key_derivation_salt) {
            Some((_, _, key)) => *key,
            None => {
                let mut key = [0u8; 32];
                pbkdf2::pbkdf2_hmac::<Sha256>(keys.primary_key.as_bytes(), keys.key_derivation_salt.as_bytes(), 65_536, &mut key);
                derived.push((keys.primary_key.clone(), keys.key_derivation_salt.clone(), key));
                key
            }
        };
        let mac = {
            use hmac::Mac;
            let mut m = <hmac::Hmac<Sha256> as Mac>::new_from_slice(&key).expect("HMAC takes any key");
            m.update(b"deltabadger-cipher-digest-v1");
            m.finalize().into_bytes().into()
        };
        Self { aead: Aes256Gcm::new(&key.into()), mac }
    }

    /// A keyed digest of `parts` (domain-separated) under a key derived from this install's encryption key: the same for the
    /// same parts while the key is, and nothing can be read back from it (#710 7b: a login's read sequence, which needs no
    /// identity key).
    pub fn digest(&self, domain: &str, parts: &[&str]) -> String {
        use hmac::Mac;
        let mut m = <hmac::Hmac<Sha256> as Mac>::new_from_slice(&self.mac).expect("HMAC takes any key");
        m.update(domain.as_bytes());
        for part in parts { m.update(&[0]); m.update(part.as_bytes()); }
        hex::encode(m.finalize().into_bytes())[..32].to_string()
    }

    pub fn encrypt(&self, plain: &str) -> String {
        self.encrypt_as(plain, None)
    }

    /// `encrypt` for a value 2.x holds as a binary string (an OTP seed from ROTP::Base32.random): the envelope
    /// names its encoding in "e", as ActiveRecord::Encryption writes it for a string that is not UTF-8.
    pub fn encrypt_binary(&self, plain: &str) -> String {
        self.encrypt_as(plain, Some("ASCII-8BIT"))
    }

    fn encrypt_as(&self, plain: &str, encoding: Option<&str>) -> String {
        let (bytes, compressed) = if plain.len() > COMPRESSION_THRESHOLD {
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            z.write_all(plain.as_bytes()).expect("in-memory write");
            (z.finish().expect("in-memory finish"), true)
        } else {
            (plain.as_bytes().to_vec(), false)
        };
        let iv: [u8; 12] = rand::random();
        let mut sealed = self.aead.encrypt(Nonce::from_slice(&iv), bytes.as_slice()).expect("AES-GCM encrypt");
        let tag = sealed.split_off(sealed.len() - 16);
        let mut headers = json!({ "iv": B64.encode(iv), "at": B64.encode(tag) });
        if let Some(encoding) = encoding {
            headers["e"] = json!(B64.encode(encoding));
        }
        if compressed {
            headers["c"] = json!(true);
        }
        json!({ "p": B64.encode(sealed), "h": headers }).to_string()
    }

    pub fn decrypt(&self, stored: &str) -> Result<String, DecryptError> {
        let Some((payload, headers)) = envelope(stored) else { return Ok(stored.to_string()) };
        let payload = payload.as_str();
        let field = |k: &str| headers.get(k).and_then(Value::as_str).ok_or_else(|| DecryptError::Malformed(format!("missing {k}")));
        let decode = |s: &str| B64.decode(s).map_err(|e| DecryptError::Malformed(e.to_string()));
        let (iv, tag) = (decode(field("iv")?)?, decode(field("at")?)?);
        if iv.len() != 12 || tag.len() != 16 {
            return Err(DecryptError::Malformed(format!("iv {} bytes, tag {} bytes", iv.len(), tag.len())));
        }
        let mut sealed = decode(payload)?;
        sealed.extend_from_slice(&tag);
        let opened = self.aead.decrypt(Nonce::from_slice(&iv), sealed.as_slice()).map_err(|_| DecryptError::Unreadable)?;
        let bytes = if headers.get("c") == Some(&Value::Bool(true)) {
            let mut out = Vec::new();
            flate2::read::ZlibDecoder::new(opened.as_slice()).read_to_end(&mut out).map_err(|e| DecryptError::Malformed(e.to_string()))?;
            out
        } else {
            opened
        };
        // "e" names the 2.x encoding when it was not UTF-8 (2FA seeds are binary strings of base32
        // text). The bytes are the same either way; anything that is not valid UTF-8 is refused here.
        String::from_utf8(bytes).map_err(|e| DecryptError::Malformed(e.to_string()))
    }
}

/// Whether a stored value is shaped as 2.x's encrypted message (ActiveRecord::Encryption::Encryptor#encrypted?, read
/// on its shape only): anything else is plaintext, which every key reads as itself.
pub fn is_envelope(stored: &str) -> bool { envelope(stored).is_some() }

/// `Some((p, h))` only for a JSON object shaped like 2.x's message; anything else is plaintext.
fn envelope(stored: &str) -> Option<(String, serde_json::Map<String, Value>)> {
    let v: Value = serde_json::from_str(stored).ok()?;
    Some((v.get("p")?.as_str()?.to_string(), v.get("h")?.as_object()?.clone()))
}

/// Whether this SECRET_KEY_BASE (as `cipher`) can read the install (PLAN-B2 r2.4), read-only. One sample of each
/// encrypted class present (the engine lease, the account identity key, any other encrypted `app_configs` row, an
/// `api_keys` credential, a user's 2FA seed), each the first stored value shaped as 2.x's encrypted message: a plain
/// value in an encrypted column reads as itself under any key (support_unencrypted_data), so it proves nothing. False
/// when samples exist and none opens: a wrong secret, under which `identity::key` would clear every known account
/// identity. One readable sample is enough: an unreadable identity key beside a readable credential is an encryption
/// reset, which identity::initialize handles. Reads only 2.x tables, which every install that passed store::check has.
pub fn reads_install(c: &rusqlite::Connection, cipher: &Cipher) -> rusqlite::Result<bool> {
    let (lease, identity) = (crate::lease::KEY, crate::identity::KEY_CONFIG);
    let classes = [
        ("SELECT value FROM app_configs WHERE key = ?1", vec![lease]),
        ("SELECT value FROM app_configs WHERE key = ?1", vec![identity]),
        ("SELECT value FROM app_configs WHERE key NOT IN (?1, ?2) ORDER BY id", vec![lease, identity]),
        ("SELECT value FROM (SELECT id, key AS value FROM api_keys UNION ALL SELECT id, secret FROM api_keys \
          UNION ALL SELECT id, passphrase FROM api_keys) ORDER BY id", vec![]),
        ("SELECT otp_secret_key FROM users ORDER BY id", vec![]),
    ];
    let mut samples = 0;
    for (sql, args) in classes {
        let mut st = c.prepare(sql)?;
        let mut rows = st.query(rusqlite::params_from_iter(args))?;
        while let Some(row) = rows.next()? {
            let Some(value) = row.get::<_, Option<String>>(0)? else { continue };
            if envelope(&value).is_none() { continue; }
            if cipher.decrypt(&value).is_ok() { return Ok(true); }
            samples += 1;
            break;
        }
    }
    Ok(samples == 0)
}

/// R2: the sole venue-text decision, before storing, returning or logging it.
pub const VENUE_TEXT_REDACTED: &str = "Venue diagnostic omitted to protect stored credentials.";
pub fn scrub_known(text: &str, values: &[&str]) -> String {
    let mut seen=std::collections::HashSet::new();
    let mut pending=vec![text.to_string()];
    while let Some(value)=pending.pop(){
        if !seen.insert(value.clone()){continue;}
        if values.iter().any(|secret|!secret.is_empty()&&value.contains(secret)){
            return VENUE_TEXT_REDACTED.into();
        }
        let percent=decode_percent(&value);
        let form=value.replace('+'," ");
        let json=unescape_json(&value);
        let html=html_escape::decode_html_entities(&value).into_owned();
        for next in [percent,form,json,html]{if next!=value&&!seen.contains(&next){pending.push(next);}}
    }
    text.into()
}
fn decode_percent(text:&str)->String{
    let mut out=Vec::with_capacity(text.len());let bytes=text.as_bytes();let mut i=0;
    while i<bytes.len(){
        if bytes[i]==b'%'&&i+2<bytes.len(){
            let digit=|c:u8|char::from(c).to_digit(16).map(|n|n as u8);
            if let (Some(a),Some(b))=(digit(bytes[i+1]),digit(bytes[i+2])){out.push(a*16+b);i+=3;continue;}
        }
        out.push(bytes[i]);i+=1;
    }
    // Invalid UTF-8 cannot contain a UTF-8 stored value across the invalid byte.
    String::from_utf8_lossy(&out).into_owned()
}
fn unescape_json(text:&str)->String{
    let mut out=String::new();let mut rest=text;
    while !rest.is_empty(){
        if rest.starts_with('\\'){
            let lengths=if rest.starts_with("\\u"){[12,6]}else{[2,2]};
            let mut decoded=None;
            for n in lengths{
                if let Some(escape)=rest.get(..n){
                    match serde_json::from_str::<String>(&format!("\"{escape}\"")){Ok(value)=>{decoded=Some((value,n));break;},Err(_)=>{ /* A literal malformed escape is retained and other decoded variants are still checked. */ }}
                }
            }
            if let Some((value,n))=decoded{out.push_str(&value);rest=&rest[n..];continue;}
        }
        let Some(ch)=rest.chars().next() else{break};out.push(ch);rest=&rest[ch.len_utf8()..];
    }
    out
}

/// Devise's database_authenticatable with this app's settings (stretches 11, no pepper).
/// 2.x's bcrypt truncates the password at 72 bytes; the bcrypt crate's `hash`/`verify` do too.
/// An error only when the system's random source has no salt to give: no password causes one.
pub fn hash_password(plain: &str) -> Result<String, bcrypt::BcryptError> {
    Ok(bcrypt::hash_with_result(plain, 11)?.format_for_version(bcrypt::Version::TwoA))
}

pub fn verify_password(plain: &str, stored_hash: &str) -> bool {
    bcrypt::verify(plain, stored_hash).unwrap_or(false)
}

/// Devise.friendly_token(20): 15 random bytes, URL-safe base64, with the look-alike letters replaced as Devise does.
/// The raw token of a confirmation and of a password reset.
pub fn friendly_token() -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 15]>()).replace('l', "s").replace('I', "x").replace('O', "y").replace('0', "z")
}

/// Devise's TokenGenerator for `users.reset_password_token`, as this app builds it: the column holds
/// HMAC-SHA256(key, raw) in hex, where key = PBKDF2-HMAC-SHA1(secret_key_base, "Devise reset_password_token", 65,536
/// rounds, 64 bytes). SHA1, not the SHA256 of AR encryption: Devise's KeyGenerator is built before the app's
/// `key_generator_hash_digest_class` applies (pinned by tests/fixtures/devise_token_vectors.json, recorded by 2.x).
/// So a link 2.x mailed before the takeover opens here, and one this build mails opens in 2.x.
#[derive(Clone)]
pub struct ResetTokens { key: [u8; 64] }

impl ResetTokens {
    /// 65,536 PBKDF2 rounds: at startup only (as `Cipher::new`), derived once per process and secret.
    pub fn new(secret_key_base: &str) -> Self {
        static DERIVED: std::sync::Mutex<Vec<(String, [u8; 64])>> = std::sync::Mutex::new(Vec::new());
        let mut derived = DERIVED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((_, key)) = derived.iter().find(|(secret, _)| secret == secret_key_base) { return Self { key: *key } }
        let mut key = [0u8; 64];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(secret_key_base.as_bytes(), b"Devise reset_password_token", 65_536, &mut key);
        derived.push((secret_key_base.to_string(), key));
        Self { key }
    }

    /// TokenGenerator#digest: `None` for a blank token (Devise digests it to `false`, which matches no row).
    pub fn digest(&self, raw: &str) -> Option<String> {
        use hmac::Mac;
        if crate::v2::blank(raw) { return None }
        let mut mac = <hmac::Hmac<Sha256> as Mac>::new_from_slice(&self.key).expect("HMAC takes any key length");
        mac.update(raw.as_bytes());
        Some(hex::encode(mac.finalize().into_bytes()))
    }

    /// TokenGenerator#generate: a fresh raw token and its digest.
    pub fn generate(&self) -> (String, String) {
        let raw = friendly_token();
        let digest = self.digest(&raw).expect("a friendly token is never blank");
        (raw, digest)
    }
}

/// ROTP::TOTP#at: RFC 6238, SHA1, 6 digits, 30-second step.
pub fn totp_at(seed_base32: &str, unix_seconds: u64) -> Option<String> {
    use hmac::Mac;
    let key = base32_decode(seed_base32)?;
    let mut mac = <hmac::Hmac<sha1::Sha1> as Mac>::new_from_slice(&key).ok()?;
    mac.update(&(unix_seconds / 30).to_be_bytes());
    let d = mac.finalize().into_bytes();
    let o = (d[19] & 0x0f) as usize;
    let n = u32::from_be_bytes([d[o] & 0x7f, d[o + 1], d[o + 2], d[o + 3]]) % 1_000_000;
    Some(format!("{n:06}"))
}

fn base32_decode(s: &str) -> Option<Vec<u8>> {
    const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let (mut bits, mut acc, mut out) = (0u32, 0u64, Vec::new());
    for c in s.trim_end_matches('=').chars() {
        acc = (acc << 5) | ALPHABET.find(c.to_ascii_uppercase())? as u64;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}
/// A venue API key, decrypted. `passphrase` is KuCoin's signing passphrase, or Alpaca's mode ("paper"/"live"; nil reads as
/// paper); Kraken and Binance have none. `ibkr` is an IBKR key's whole material (key = consumer key, secret = the encrypted
/// access token secret), filled only for an IBKR key whose columns are all present.
#[derive(Clone)]
pub struct Credentials { pub key: String, pub secret: String, pub passphrase: Option<String>, pub redaction_values: Vec<String>, pub ibkr: Option<Box<crate::venue::signers::ibkr::Material>>,
    /// PLAN-okx-eea D4: the OKX host the key authenticated on (`okx_eea_keys`); Global for every other venue's key.
    pub okx_region: crate::venue::okx::OkxRegion }
impl std::fmt::Debug for Credentials { fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{f.write_str("Credentials { [redacted] }")} }
impl PartialEq for Credentials { fn eq(&self,other:&Self)->bool{self.key==other.key&&self.secret==other.secret&&self.passphrase==other.passphrase} }
impl Eq for Credentials {}
impl Credentials {
    pub fn venue_text(&self,text:&str)->String{
        let mut values=self.redaction_values.iter().map(String::as_str).collect::<Vec<_>>();
        values.extend([self.key.as_str(),self.secret.as_str()]);if let Some(passphrase)=&self.passphrase{values.push(passphrase);}
        scrub_known(text,&values)
    }
}
