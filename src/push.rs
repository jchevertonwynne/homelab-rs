//! Web push: a notification to a phone whose page is closed.
//!
//! The protocol pieces are written out here rather than taken from a web push
//! crate, which would pull in OpenSSL, the one thing a static musl image is
//! arranged to avoid:
//!
//!   - RFC 8292 (VAPID): an ES256 JWT naming the push service, signed with the
//!     key the page subscribed with.
//!   - RFC 8291 + RFC 8188: the payload, encrypted to the browser's key with
//!     ECDH, HKDF and AES-128-GCM in a single aes128gcm record.
//!
//! An app will POST to whatever endpoint a page hands it, so endpoints are
//! restricted to the known push services. Without that it is a relay into the
//! cluster's network for anyone signed in.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead as _, KeyInit as _};
use aes_gcm::{Aes128Gcm, Nonce};
use anyhow::{Context as _, Result};
use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hkdf::Hkdf;
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::Generate as _;
use p256::elliptic_curve::sec1::ToSec1Point as _;
use p256::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

const MAX_ENDPOINT_CHARS: usize = 1024;

/// The browsers' push services. Chrome and Android use FCM, Firefox uses
/// Mozilla's, Safari and iOS home-screen apps use Apple's, Edge uses WNS.
fn allowed_host(host: &str) -> bool {
    host == "fcm.googleapis.com"
        || host == "updates.push.services.mozilla.com"
        || host.ends_with(".push.apple.com")
        || host.ends_with(".notify.windows.com")
}

/// https://<allowed host>/..., with no port or credentials: the origin the
/// VAPID token is addressed to, or None.
fn endpoint_origin(endpoint: &str) -> Option<String> {
    if endpoint.len() > MAX_ENDPOINT_CHARS {
        return None;
    }
    let rest = endpoint.strip_prefix("https://")?;
    let host = &rest[..rest.find('/')?];
    let ok = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    (ok && allowed_host(host)).then(|| format!("https://{host}"))
}

/// What a page subscribes against, and every message is signed with. Losing it
/// ends every subscription made with it.
struct Vapid {
    key: SigningKey,
    /// The uncompressed public point, base64url.
    public: String,
}

impl Vapid {
    fn new(key: SigningKey) -> Self {
        let point = key.verifying_key().to_sec1_point(false);
        Vapid {
            public: B64.encode(point.as_bytes()),
            key,
        }
    }

    fn authorization(&self, origin: &str, contact: &str, now_secs: u64) -> String {
        let header = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = serde_json::json!({
            "aud": origin,
            "exp": now_secs + 12 * 3600,
            "sub": contact,
        });
        let claims = B64.encode(claims.to_string());
        let signed = format!("{header}.{claims}");
        let sig: Signature = self.key.sign(signed.as_bytes());
        format!(
            "vapid t={signed}.{}, k={}",
            B64.encode(sig.to_bytes()),
            self.public
        )
    }
}

/// A browser to send to, as `PushSubscription.toJSON()` gives it. Together
/// these are the browser's secret: whoever has them, and the key, can notify it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Subscription {
    pub endpoint: String,
    pub keys: Keys,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Keys {
    pub p256dh: String,
    pub auth: String,
}

impl Subscription {
    /// Whether it is for a known push service and could be sent to.
    pub fn is_valid(&self) -> bool {
        endpoint_origin(&self.endpoint).is_some() && Receiver::parse(&self.keys).is_some()
    }
}

/// How a message is delivered.
#[derive(Clone, Copy, Debug)]
pub struct Delivery {
    /// How long the push service keeps trying a phone that is off.
    pub ttl: Duration,
    /// Worth waking a sleeping phone for.
    pub urgent: bool,
}

/// What came of sending one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sent {
    Yes,
    /// The browser unsubscribed, or the subscription expired: forget it.
    Gone,
    /// Why is in the log.
    No,
}

/// Sends web push messages. Cheap to clone.
#[derive(Clone)]
pub struct Sender {
    vapid: Arc<Vapid>,
    contact: Arc<str>,
    http: reqwest::Client,
}

impl Sender {
    /// `key` is [`Sender::new_key`]'s, kept since. `contact` is a URL push
    /// services could complain to: not an address, which would be given to all
    /// of them.
    pub fn new(key: &str, contact: &str) -> Result<Sender> {
        let key = B64.decode(key).context("the push key is not base64url")?;
        let key = SigningKey::from_slice(&key).context("the push key is not a P-256 key")?;
        Ok(Sender {
            vapid: Arc::new(Vapid::new(key)),
            contact: contact.into(),
            http: reqwest::Client::builder()
                .tls_backend_preconfigured(tls())
                .timeout(Duration::from_secs(15))
                .build()
                .context("an HTTPS client")?,
        })
    }

    /// A private key. Keep it: every subscription is made against one.
    pub fn new_key() -> String {
        B64.encode(SigningKey::generate().to_bytes())
    }

    /// The `applicationServerKey` a page subscribes with.
    pub fn public_key(&self) -> &str {
        &self.vapid.public
    }

    /// Sends `payload`, which the page's service worker reads as it likes.
    pub async fn send(&self, to: &Subscription, payload: &[u8], how: Delivery) -> Sent {
        let (Some(origin), Some(receiver)) =
            (endpoint_origin(&to.endpoint), Receiver::parse(&to.keys))
        else {
            return Sent::Gone;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let res = self
            .http
            .post(&to.endpoint)
            .header(
                "Authorization",
                self.vapid.authorization(&origin, &self.contact, now),
            )
            .header("Content-Encoding", "aes128gcm")
            .header("Content-Type", "application/octet-stream")
            .header("TTL", how.ttl.as_secs().to_string())
            .header("Urgency", if how.urgent { "high" } else { "normal" })
            .body(encrypt(&receiver, payload))
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => Sent::Yes,
            Ok(r) if matches!(r.status(), StatusCode::NOT_FOUND | StatusCode::GONE) => Sent::Gone,
            Ok(r) => {
                tracing::warn!(status = %r.status(), origin, "push refused");
                Sent::No
            }
            // Without the URL, which is the browser's secret.
            Err(e) => {
                tracing::warn!(error = %e.without_url(), origin, "push failed");
                Sent::No
            }
        }
    }
}

struct Receiver {
    public: PublicKey,
    public_bytes: Vec<u8>,
    auth: [u8; 16],
}

impl Receiver {
    fn parse(keys: &Keys) -> Option<Receiver> {
        let public_bytes = B64.decode(keys.p256dh.trim_end_matches('=')).ok()?;
        let public = PublicKey::from_sec1_bytes(&public_bytes).ok()?;
        let auth: [u8; 16] = B64
            .decode(keys.auth.trim_end_matches('='))
            .ok()?
            .try_into()
            .ok()?;
        Some(Receiver {
            public,
            public_bytes,
            auth,
        })
    }
}

/// RFC 8291: one aes128gcm record holding `plaintext`, encrypted to `to`.
fn encrypt(to: &Receiver, plaintext: &[u8]) -> Vec<u8> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).expect("the system's random source always works");
    encrypt_with(to, plaintext, &SecretKey::generate(), salt)
}

fn encrypt_with(to: &Receiver, plaintext: &[u8], ours: &SecretKey, salt: [u8; 16]) -> Vec<u8> {
    let our_public = ours.public_key().to_sec1_point(false);
    let shared = p256::ecdh::diffie_hellman(ours.to_nonzero_scalar(), to.public.as_affine());

    // The input key material mixes in the subscription's auth secret, so a
    // push service that sees every key exchange still cannot read payloads.
    let mut info = b"WebPush: info\0".to_vec();
    info.extend_from_slice(&to.public_bytes);
    info.extend_from_slice(our_public.as_bytes());
    let mut ikm = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&to.auth), shared.raw_secret_bytes())
        .expand(&info, &mut ikm)
        .expect("32 bytes is a valid HKDF-SHA256 length");

    let prk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut cek = [0u8; 16];
    let mut nonce = [0u8; 12];
    prk.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .expect("valid length");
    prk.expand(b"Content-Encoding: nonce\0", &mut nonce)
        .expect("valid length");

    // 0x02 marks the last (here, only) record; no padding after it.
    let mut record = plaintext.to_vec();
    record.push(2);
    let sealed = Aes128Gcm::new_from_slice(&cek)
        .expect("16-byte key")
        .encrypt(&Nonce::from(nonce), record.as_slice())
        .expect("AES-GCM encryption of an in-memory buffer cannot fail");

    // The aes128gcm header: salt, record size, and our public key as keyid.
    let mut body = Vec::with_capacity(86 + sealed.len());
    body.extend_from_slice(&salt);
    body.extend_from_slice(&4096u32.to_be_bytes());
    body.push(our_public.as_bytes().len() as u8);
    body.extend_from_slice(our_public.as_bytes());
    body.extend_from_slice(&sealed);
    body
}

/// Verifies against Mozilla's roots, compiled into the binary. reqwest would
/// otherwise read the system's store, and a scratch image has none.
fn tls() -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Deprecated for lacking post-quantum key exchange, which rustls offers
    // only through aws-lc-rs; Cargo.toml says why this is built on ring.
    #[expect(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring supports TLS 1.2 and 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_push_services_are_reachable() {
        for ok in [
            "https://fcm.googleapis.com/fcm/send/abc",
            "https://web.push.apple.com/QGx",
            "https://updates.push.services.mozilla.com/wpush/v2/x",
            "https://wns2-db5p.notify.windows.com/w/?token=x",
        ] {
            assert!(endpoint_origin(ok).is_some(), "{ok}");
        }
        for bad in [
            "http://fcm.googleapis.com/fcm/send/abc",
            "https://fcm.googleapis.com:8443/x",
            "https://user@fcm.googleapis.com/x",
            "https://evil.example/fcm.googleapis.com/x",
            "https://fcm.googleapis.com.evil.example/x",
            "https://weight-tracker.apps.svc.cluster.local/x",
            "https://10.0.0.1/x",
            "https://fcm.googleapis.com",
        ] {
            assert!(endpoint_origin(bad).is_none(), "{bad}");
        }
    }

    /// Decrypts as a browser would, so the encryption is tested against the
    /// RFC's own steps rather than against itself.
    #[test]
    fn a_browser_can_decrypt_the_payload() {
        let browser = SecretKey::generate();
        let browser_pub = browser.public_key().to_sec1_point(false);
        let auth = [7u8; 16];
        let keys = Keys {
            p256dh: B64.encode(browser_pub.as_bytes()),
            auth: B64.encode(auth),
        };
        let to = Receiver::parse(&keys).unwrap();
        let body = encrypt(&to, b"{\"title\":\"hi\"}");

        let salt = &body[..16];
        assert_eq!(&body[16..20], &4096u32.to_be_bytes());
        let idlen = body[20] as usize;
        let server_pub = PublicKey::from_sec1_bytes(&body[21..21 + idlen]).unwrap();
        let sealed = &body[21 + idlen..];

        let shared =
            p256::ecdh::diffie_hellman(browser.to_nonzero_scalar(), server_pub.as_affine());
        let mut info = b"WebPush: info\0".to_vec();
        info.extend_from_slice(browser_pub.as_bytes());
        info.extend_from_slice(&body[21..21 + idlen]);
        let mut ikm = [0u8; 32];
        Hkdf::<Sha256>::new(Some(&auth), shared.raw_secret_bytes())
            .expand(&info, &mut ikm)
            .unwrap();
        let prk = Hkdf::<Sha256>::new(Some(salt), &ikm);
        let (mut cek, mut nonce) = ([0u8; 16], [0u8; 12]);
        prk.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
            .unwrap();
        prk.expand(b"Content-Encoding: nonce\0", &mut nonce)
            .unwrap();
        let plain = Aes128Gcm::new_from_slice(&cek)
            .unwrap()
            .decrypt(&Nonce::from(nonce), sealed)
            .unwrap();
        assert_eq!(plain, b"{\"title\":\"hi\"}\x02");
    }

    /// The worked example in RFC 8291, section 5. The test above decrypts with
    /// the same crates that encrypted, so it would not notice them both
    /// changing; this one would.
    #[test]
    fn encryption_matches_the_rfcs_example() {
        let to = Receiver::parse(&Keys {
            p256dh: "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx\
                     aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"
                .into(),
            auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
        })
        .unwrap();
        let ours = B64
            .decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw")
            .unwrap();
        let ours = SecretKey::from_slice(&ours).unwrap();
        let salt = B64.decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap();
        let body = encrypt_with(
            &to,
            b"When I grow up, I want to be a watermelon",
            &ours,
            salt.try_into().unwrap(),
        );
        assert_eq!(
            B64.encode(body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml\
             mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT\
             pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn vapid_token_verifies_with_the_public_key() {
        use p256::ecdsa::VerifyingKey;
        use p256::ecdsa::signature::Verifier as _;
        let v = Sender::new(&Sender::new_key(), "https://app.test/").unwrap();
        let v = v.vapid;
        let auth = v.authorization("https://fcm.googleapis.com", "https://app.test/", 1_000);
        let (t, k) = auth
            .strip_prefix("vapid t=")
            .unwrap()
            .split_once(", k=")
            .unwrap();
        assert_eq!(k, v.public);
        let (signed, sig) = t.rsplit_once('.').unwrap();
        let claims: serde_json::Value =
            serde_json::from_slice(&B64.decode(signed.split('.').nth(1).unwrap()).unwrap())
                .unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["exp"], 1_000 + 12 * 3600);
        let key = VerifyingKey::from_sec1_bytes(&B64.decode(k).unwrap()).unwrap();
        let sig = Signature::from_slice(&B64.decode(sig).unwrap()).unwrap();
        key.verify(signed.as_bytes(), &sig).unwrap();
    }

    #[test]
    fn a_key_is_kept() {
        let key = Sender::new_key();
        let one = Sender::new(&key, "https://app.test/").unwrap();
        let again = Sender::new(&key, "https://app.test/").unwrap();
        assert_eq!(one.public_key(), again.public_key());
        for bad in ["", "AAAA", "not base64url"] {
            assert!(Sender::new(bad, "https://app.test/").is_err());
        }
    }
}
