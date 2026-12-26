//! A small SSH client: log in with a private key and run a command.
//!
//! Only Quick Install uses it (`api::quick_install`). It runs in this process
//! and in memory: the key is never written to a file, put on a command line or
//! handed to an SSH agent. A connection goes nowhere until the server's host
//! key is the one the admin confirmed, so the key is only ever used against
//! that server.
//!
//! Errors carry no text from the SSH library or the server: [`SshError`] only
//! says which step failed.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client::{self, AuthResult, Handle};
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{ChannelMsg, ChannelReadHalf, Disconnect};
use serde::{Deserialize, Deserializer};
use tokio::net::TcpStream;
use zeroize::Zeroizing;

/// Reaching the server and agreeing on encryption.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Logging in, once connected.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Output still on its way after a command has ended.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Text that must not be shown: wiped when dropped, and without `Debug`, so it
/// cannot end up in a log line by accident.
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|text| Self(Zeroizing::new(text)))
    }
}

/// Why a step failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshError {
    /// The name has no address.
    Unresolved,
    /// Nothing accepts connections there.
    Unreachable,
    Timeout,
    /// Something answers, but no SSH session could be set up with it.
    NoHandshake,
    /// The host key is not the confirmed one.
    HostKeyChanged,
    /// The server does not accept this key for this user.
    LoginRefused,
    ConnectionLost,
    /// The text is no private key, or the passphrase is wrong.
    BadKey,
    PassphraseNeeded,
}

impl SshError {
    /// Name of the message in the `quick_install.errors` catalog section.
    pub fn code(self) -> &'static str {
        match self {
            Self::Unresolved => "unresolved",
            Self::Unreachable => "unreachable",
            Self::Timeout => "timeout",
            Self::NoHandshake => "no_handshake",
            Self::HostKeyChanged => "host_key_changed",
            Self::LoginRefused => "login_refused",
            Self::ConnectionLost => "connection_lost",
            Self::BadKey => "bad_key",
            Self::PassphraseNeeded => "passphrase_needed",
        }
    }
}

/// Read a private key: OpenSSH, PEM (RSA, EC, PKCS#8) or PuTTY.
///
/// Deriving a key from a passphrase is slow on purpose; call this off the
/// async threads.
pub fn parse_key(text: &Secret, passphrase: Option<&Secret>) -> Result<PrivateKey, SshError> {
    let text = text.expose().trim();
    // First without the passphrase: one given for a key that has none is
    // ignored, as `ssh` does.
    let plain = russh::keys::decode_secret_key(text, None);
    if let Ok(key) = plain {
        return Ok(key);
    }
    if let Some(passphrase) = passphrase {
        return russh::keys::decode_secret_key(text, Some(passphrase.expose()))
            .map_err(|_| SshError::BadKey);
    }
    let encrypted = matches!(plain, Err(russh::keys::Error::KeyIsEncrypted))
        || text.contains("ENCRYPTED")
        || text.contains("Encryption: aes");
    Err(if encrypted {
        SshError::PassphraseNeeded
    } else {
        SshError::BadKey
    })
}

/// What identifies a server: shown to the admin, who compares it with the
/// server's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKey {
    pub algorithm: String,
    /// `SHA256:…`, as `ssh` and `ssh-keygen -l` print it.
    pub fingerprint: String,
}

/// Lets a connection continue only with the confirmed host key, and notes the
/// one that was presented. With nothing confirmed no connection continues.
struct HostKeyCheck {
    confirmed: Option<String>,
    seen: Arc<Mutex<Option<HostKey>>>,
}

impl client::Handler for HostKeyCheck {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        presented: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = presented.public_key();
        let host_key = HostKey {
            algorithm: key.algorithm().to_string(),
            fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
        };
        let accepted = self.confirmed.as_deref() == Some(host_key.fingerprint.as_str());
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(host_key);
        Ok(accepted)
    }
}

async fn within<T>(
    limit: Duration,
    step: impl std::future::Future<Output = Result<T, SshError>>,
) -> Result<T, SshError> {
    tokio::time::timeout(limit, step)
        .await
        .unwrap_or(Err(SshError::Timeout))
}

/// Connect and set up encryption. Returns the host key presented, if it got
/// that far, next to the outcome.
async fn open(
    host: &str,
    port: u16,
    confirmed: Option<&str>,
) -> (Result<Handle<HostKeyCheck>, SshError>, Option<HostKey>) {
    let seen = Arc::new(Mutex::new(None));
    let check = HostKeyCheck {
        confirmed: confirmed.map(str::to_string),
        seen: seen.clone(),
    };
    let mut config = client::Config::default();
    // A server that goes silent is noticed; a long quiet step of the install
    // is not taken for one, as the server still answers the keepalives.
    config.keepalive_interval = Some(Duration::from_secs(15));
    config.inactivity_timeout = Some(Duration::from_secs(120));

    let session = within(CONNECT_TIMEOUT, async {
        let addresses: Vec<_> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| SshError::Unresolved)?
            .collect();
        if addresses.is_empty() {
            return Err(SshError::Unresolved);
        }
        let stream = TcpStream::connect(&addresses[..])
            .await
            .map_err(|_| SshError::Unreachable)?;
        client::connect_stream(Arc::new(config), stream, check)
            .await
            .map_err(|_| SshError::NoHandshake)
    })
    .await;
    let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).take();
    (session, seen)
}

/// Ask a server for its host key. Nothing is sent to log in.
pub async fn fetch_host_key(host: &str, port: u16) -> Result<HostKey, SshError> {
    match open(host, port, None).await {
        (_, Some(host_key)) => Ok(host_key),
        (Err(e), None) => Err(e),
        (Ok(_), None) => Err(SshError::NoHandshake),
    }
}

/// A logged-in connection. Dropping it closes the connection.
pub struct Session(Handle<HostKeyCheck>);

/// Log in as `user`. The key is not used unless the server presents the host
/// key with the `confirmed` fingerprint, and is dropped before this returns.
pub async fn login(
    host: &str,
    port: u16,
    user: &str,
    key: PrivateKey,
    confirmed: &str,
) -> Result<Session, SshError> {
    let (session, seen) = open(host, port, Some(confirmed)).await;
    let mut session = match (session, seen) {
        (Ok(session), _) => session,
        (Err(_), Some(seen)) if seen.fingerprint != confirmed => {
            return Err(SshError::HostKeyChanged)
        }
        (Err(e), _) => return Err(e),
    };
    within(LOGIN_TIMEOUT, async {
        // RSA keys sign with SHA-2 even if the server does not say it can:
        // SHA-1 signatures are not worth falling back to.
        let hash = match session.best_supported_rsa_hash().await {
            Ok(Some(Some(hash))) => hash,
            _ => HashAlg::Sha256,
        };
        let key = PrivateKeyWithHashAlg::new(Arc::new(key), Some(hash));
        match session.authenticate_publickey(user, key).await {
            Ok(AuthResult::Success) => Ok(()),
            Err(_) if session.is_closed() => Err(SshError::ConnectionLost),
            Ok(AuthResult::Failure { .. }) | Err(_) => Err(SshError::LoginRefused),
        }
    })
    .await?;
    Ok(Session(session))
}

/// Where a piece of output came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Session {
    /// Run `command` with `input` as its standard input and hand its output to
    /// `on_output` as it comes. Returns the exit code, `None` when the command
    /// was refused, killed or cut off.
    pub async fn run(
        &self,
        command: &str,
        input: Vec<u8>,
        mut on_output: impl FnMut(Stream, &[u8]),
    ) -> Result<Option<u32>, SshError> {
        let lost = |_| SshError::ConnectionLost;
        let channel = self.0.channel_open_session().await.map_err(lost)?;
        let (mut read, write) = channel.split();
        write.exec(true, command).await.map_err(lost)?;
        let send = async {
            // A command that ends without reading its input is no error here:
            // its exit code tells.
            if write.data_bytes(input).await.is_ok() {
                let _ = write.eof().await;
            }
        };
        tokio::pin!(send);

        let mut sent = false;
        let mut exit = None;
        loop {
            let message = tokio::select! {
                () = &mut send, if !sent => {
                    sent = true;
                    continue;
                }
                message = next(&mut read, exit.is_some()) => message,
            };
            match message {
                Some(ChannelMsg::Data { data }) => on_output(Stream::Stdout, &data),
                Some(ChannelMsg::ExtendedData { data, .. }) => on_output(Stream::Stderr, &data),
                Some(ChannelMsg::ExitStatus { exit_status }) => exit = Some(exit_status),
                Some(ChannelMsg::Failure | ChannelMsg::Close) | None => break,
                Some(_) => {}
            }
        }
        Ok(exit)
    }

    /// Say goodbye instead of just hanging up. A server that stopped reading
    /// is not waited for.
    pub async fn close(self) {
        let goodbye = self.0.disconnect(Disconnect::ByApplication, "", "en");
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, goodbye).await;
    }
}

/// The next message. Once the command has `ended`, only wait for what is still
/// on its way: something it left running may hold the channel open for good.
async fn next(read: &mut ChannelReadHalf, ended: bool) -> Option<ChannelMsg> {
    if ended {
        tokio::time::timeout(DRAIN_TIMEOUT, read.wait())
            .await
            .unwrap_or(None)
    } else {
        read.wait().await
    }
}

/// An SSH server inside the test process.
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use russh::keys::ssh_key::LineEnding;
    use russh::keys::{Algorithm, PublicKey};
    use russh::server::{self, Auth, Msg};
    use russh::{Channel, ChannelId};

    pub(crate) fn new_key() -> PrivateKey {
        PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap()
    }

    pub(crate) fn pem(key: &PrivateKey) -> String {
        key.to_openssh(LineEnding::LF).unwrap().to_string()
    }

    fn secret(text: &str) -> Secret {
        Secret(Zeroizing::new(text.to_string()))
    }

    /// Answers a command (with its input) by output and exit code.
    type Answer = fn(&str, &[u8]) -> (String, u32);

    #[derive(Clone)]
    struct Fake {
        allowed: PublicKey,
        answer: Answer,
        logins: Arc<Mutex<Vec<String>>>,
        command: String,
        input: Vec<u8>,
    }

    impl server::Handler for Fake {
        type Error = russh::Error;

        async fn auth_publickey_offered(
            &mut self,
            user: &str,
            offer: server::PublicKeyOffer<'_>,
        ) -> Result<Auth, Self::Error> {
            self.logins.lock().unwrap().push(user.to_string());
            Ok(if offer.public_key.key_data() == self.allowed.key_data() {
                Auth::Accept
            } else {
                Auth::reject()
            })
        }

        async fn auth_publickey(
            &mut self,
            _user: &str,
            _key: server::VerifiedPublicKey<'_>,
        ) -> Result<Auth, Self::Error> {
            Ok(Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: Channel<Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.command = String::from_utf8_lossy(data).into_owned();
            session.channel_success(channel)
        }

        async fn data(
            &mut self,
            _channel: ChannelId,
            data: &[u8],
            _session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.input.extend_from_slice(data);
            Ok(())
        }

        async fn channel_eof(
            &mut self,
            channel: ChannelId,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            let (output, code) = (self.answer)(&self.command, &self.input);
            self.input.clear();
            session.data(channel, output.into_bytes())?;
            session.exit_status_request(channel, code)?;
            session.eof(channel)?;
            session.close(channel)
        }
    }

    pub(crate) struct FakeServer {
        pub port: u16,
        pub fingerprint: String,
        /// The user of every login attempt.
        pub logins: Arc<Mutex<Vec<String>>>,
    }

    pub(crate) async fn fake_server(allowed: &PrivateKey, answer: Answer) -> FakeServer {
        let host_key = new_key();
        let fingerprint = host_key.fingerprint(HashAlg::Sha256).to_string();
        let mut config = server::Config::default();
        config.keys = vec![host_key];
        config.auth_rejection_time = Duration::from_millis(1);
        let config = Arc::new(config);
        let logins = Arc::new(Mutex::new(Vec::new()));
        let handler = Fake {
            allowed: allowed.public_key().clone(),
            answer,
            logins: logins.clone(),
            command: String::new(),
            input: Vec::new(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (config, handler) = (config.clone(), handler.clone());
                tokio::spawn(async move {
                    if let Ok(session) = server::run_stream(config, stream, handler).await {
                        let _ = session.await;
                    }
                });
            }
        });
        FakeServer {
            port,
            fingerprint,
            logins,
        }
    }

    fn echo(command: &str, input: &[u8]) -> (String, u32) {
        (format!("{command}: {}", String::from_utf8_lossy(input)), 7)
    }

    #[tokio::test]
    async fn the_host_key_is_read_without_logging_in() {
        let server = fake_server(&new_key(), echo).await;
        let host_key = fetch_host_key("127.0.0.1", server.port).await.unwrap();
        assert_eq!(host_key.fingerprint, server.fingerprint);
        assert_eq!(host_key.algorithm, "ssh-ed25519");
        assert!(server.logins.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_command_gets_its_input_and_returns_output_and_code() {
        let key = new_key();
        let server = fake_server(&key, echo).await;
        let session = login("127.0.0.1", server.port, "ubuntu", key, &server.fingerprint)
            .await
            .ok()
            .unwrap();
        let mut output = Vec::new();
        // Larger than one packet.
        let input = "x".repeat(100_000);
        let code = session
            .run("cat", input.clone().into_bytes(), |stream, data| {
                assert_eq!(stream, Stream::Stdout);
                output.extend_from_slice(data);
            })
            .await
            .unwrap();
        assert_eq!(code, Some(7));
        assert_eq!(String::from_utf8(output).unwrap(), format!("cat: {input}"));
        // A second one on the same connection.
        let code = session.run("true", Vec::new(), |_, _| {}).await.unwrap();
        assert_eq!(code, Some(7));
        session.close().await;
        assert_eq!(*server.logins.lock().unwrap(), ["ubuntu"]);
    }

    #[tokio::test]
    async fn the_key_is_not_used_with_another_host_key() {
        let key = new_key();
        let server = fake_server(&key, echo).await;
        let other = new_key().fingerprint(HashAlg::Sha256).to_string();
        for confirmed in [other.as_str(), "", "SHA256:"] {
            let result = login("127.0.0.1", server.port, "root", key.clone(), confirmed).await;
            assert_eq!(result.err(), Some(SshError::HostKeyChanged));
        }
        assert!(server.logins.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn each_failure_has_its_own_error() {
        let server = fake_server(&new_key(), echo).await;
        let wrong = login(
            "127.0.0.1",
            server.port,
            "root",
            new_key(),
            &server.fingerprint,
        )
        .await;
        assert_eq!(wrong.err(), Some(SshError::LoginRefused));

        let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        assert_eq!(
            fetch_host_key("127.0.0.1", port).await,
            Err(SshError::Unreachable)
        );

        // Answers, but is no SSH server.
        let web = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = web.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = web.accept().await {
                drop(stream);
            }
        });
        assert_eq!(
            fetch_host_key("127.0.0.1", port).await,
            Err(SshError::NoHandshake)
        );
    }

    #[test]
    fn keys_are_read_with_and_without_a_passphrase() {
        let key = new_key();
        let same = |read: Result<PrivateKey, SshError>| {
            read.unwrap().public_key().key_data() == key.public_key().key_data()
        };
        let plain = format!("\n  {}\r\n", pem(&key).replace('\n', "\r\n"));
        assert!(same(parse_key(&secret(&plain), None)));
        assert!(same(parse_key(&secret(&plain), Some(&secret("unneeded")))));

        let locked = pem(&key.encrypt(&mut rand::rng(), "open sesame").unwrap());
        let locked = secret(&locked);
        assert!(same(parse_key(&locked, Some(&secret("open sesame")))));
        assert_eq!(
            parse_key(&locked, Some(&secret("wrong"))).err(),
            Some(SshError::BadKey)
        );
        assert_eq!(
            parse_key(&locked, None).err(),
            Some(SshError::PassphraseNeeded)
        );

        let public = key.public_key().to_openssh().unwrap();
        for text in ["", "hello", public.as_str(), &plain[..80]] {
            assert_eq!(parse_key(&secret(text), None).err(), Some(SshError::BadKey));
        }
    }
}
