//! Import of mRemoteNG connection files (`confCons.xml`).
//!
//! The tree of containers and connections becomes folders and hosts; only
//! SSH connections are taken, since that is all Alis speaks. Passwords
//! are stored encrypted in the file and are decrypted here:
//!
//! - file format 2.6 and later (mRemoteNG 1.75+): AES-256-GCM, the key
//!   derived with PBKDF2-HMAC-SHA1; each value is base64 of
//!   `salt(16) | nonce(16) | ciphertext | tag(16)`, the salt doubling as the
//!   associated data;
//! - older files: AES-128-CBC with the MD5 of the password as key; each value
//!   is base64 of `iv(16) | ciphertext`.
//!
//! The password is mRemoteNG's master password, or its built-in default
//! when the user never set one.

use crate::config::{Auth, Backend, Folder, Host, Node, new_id};
use crate::vault::Secret;
use aes::cipher::{BlockCipherDecrypt, KeyInit};
use aes_gcm::aead::{Aead, Payload};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

type Gcm = aes_gcm::AesGcm<aes::Aes256, aes_gcm::aead::consts::U16>;

/// What mRemoteNG encrypts with when no master password has been set.
const DEFAULT_PASSWORD: &str = "mR3m";
/// The `Protected` attribute is one of these, encrypted.
const MARKERS: [&str; 2] = ["ThisIsNotProtected", "ThisIsProtected"];

pub struct Imported {
    pub nodes: Vec<Node>,
    /// Passwords by (new) host id.
    pub secrets: HashMap<String, Secret>,
    pub hosts: usize,
    /// Connections left out because they are not SSH, by protocol.
    pub skipped: BTreeMap<String, usize>,
    /// Passwords that could not be decrypted.
    pub unreadable: usize,
}

impl Imported {
    /// "RDP 12, VNC 2"
    pub fn skipped_text(&self) -> String {
        let parts: Vec<String> = self.skipped.iter().map(|(protocol, n)| format!("{protocol} {n}")).collect();
        parts.join(", ")
    }

    /// What besides the plain counts is worth telling the user.
    pub fn note(&self) -> String {
        let mut notes = Vec::new();
        let skipped: usize = self.skipped.values().sum();
        if skipped > 0 {
            notes.push(format!("skipped {skipped} that are not SSH ({})", self.skipped_text()));
        }
        if self.unreadable > 0 {
            notes.push(format!("{} password(s) could not be decrypted", self.unreadable));
        }
        notes.join("; ")
    }
}

/// Does this text look like an mRemoteNG connections file?
pub fn looks_like(text: &str) -> bool {
    let start: String = text.trim_start_matches('\u{feff}').trim_start().chars().take(600).collect();
    start.starts_with('<') && start.contains("Connections") && start.contains("ConfVersion")
}

/// Where mRemoteNG keeps its connections, as far as it can be found from
/// here: `%APPDATA%\mRemoteNG` on Windows, the same through `/mnt/c` in WSL.
pub fn default_file() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        candidates.push(PathBuf::from(appdata).join("mRemoteNG").join("confCons.xml"));
    }
    if let Ok(users) = std::fs::read_dir("/mnt/c/Users") {
        for user in users.flatten() {
            candidates.push(user.path().join("AppData/Roaming/mRemoteNG/confCons.xml"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

// ---------------------------------------------------------------------------
// Decryption
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scheme {
    /// AES-256-GCM, PBKDF2-HMAC-SHA1 with this many iterations.
    Gcm(u32),
    /// AES-128-CBC keyed with MD5(password).
    Legacy,
}

/// mRemoteNG (BouncyCastle's PKCS#5 conversion) uses the low byte of each
/// UTF-16 unit of the password.
fn password_bytes(password: &str) -> Vec<u8> {
    password.encode_utf16().map(|unit| unit as u8).collect()
}

fn decrypt_gcm(data: &[u8], password: &str, iterations: u32) -> Option<Vec<u8>> {
    if data.len() < 16 + 16 + 16 {
        return None;
    }
    let (salt, rest) = data.split_at(16);
    let (nonce, sealed) = rest.split_at(16);
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(&password_bytes(password), salt, iterations, &mut key);
    let nonce: [u8; 16] = nonce.try_into().ok()?;
    Gcm::new(&key.into()).decrypt(&nonce.into(), Payload { msg: sealed, aad: salt }).ok()
}

fn decrypt_legacy(data: &[u8], password: &str) -> Option<Vec<u8>> {
    if data.len() < 32 || data.len() % 16 != 0 {
        return None;
    }
    let key = md5::compute(password.as_bytes()).0;
    let cipher = aes::Aes128::new(&key.into());
    let mut plain = Vec::with_capacity(data.len() - 16);
    for (previous, block) in data.chunks(16).zip(data.chunks(16).skip(1)) {
        let mut out: [u8; 16] = block.try_into().ok()?;
        cipher.decrypt_block((&mut out).into());
        plain.extend(out.iter().zip(previous).map(|(a, b)| a ^ b));
    }
    // PKCS#7 padding.
    let pad = *plain.last()? as usize;
    if pad == 0 || pad > 16 || plain[plain.len() - pad..].iter().any(|b| *b as usize != pad) {
        return None;
    }
    plain.truncate(plain.len() - pad);
    Some(plain)
}

fn decrypt(scheme: Scheme, value: &str, password: &str) -> Option<String> {
    let data = STANDARD.decode(value.trim()).ok()?;
    let plain = match scheme {
        Scheme::Gcm(iterations) => decrypt_gcm(&data, password, iterations),
        Scheme::Legacy => decrypt_legacy(&data, password),
    }?;
    String::from_utf8(plain).ok()
}

// ---------------------------------------------------------------------------
// The file
// ---------------------------------------------------------------------------

fn truthy(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

/// The settings a connection can take over from its container.
#[derive(Clone, Default)]
struct Inherited {
    user: String,
    password: String,
    port: String,
    protocol: String,
    description: String,
    ssh_options: String,
}

impl Inherited {
    fn of(node: roxmltree::Node, parent: Option<&Inherited>) -> Inherited {
        let pick = |name: &str, flag: &str, from: fn(&Inherited) -> &String| match parent {
            Some(parent) if truthy(node.attribute(flag)) => from(parent).clone(),
            _ => node.attribute(name).unwrap_or_default().to_string(),
        };
        Inherited {
            user: pick("Username", "InheritUsername", |p| &p.user),
            password: pick("Password", "InheritPassword", |p| &p.password),
            port: pick("Port", "InheritPort", |p| &p.port),
            protocol: pick("Protocol", "InheritProtocol", |p| &p.protocol),
            description: pick("Descr", "InheritDescription", |p| &p.description),
            ssh_options: pick("SSHOptions", "InheritSSHOptions", |p| &p.ssh_options),
        }
    }
}

struct Reader<'a> {
    /// Scheme and password for the stored passwords; `None`: unreadable.
    key: Option<(Scheme, &'a str)>,
    /// Decrypted values by their encrypted form (inherited ones repeat).
    seen: HashMap<String, Option<String>>,
    out: Imported,
}

impl Reader<'_> {
    fn children(&mut self, parent: roxmltree::Node, inherited: Option<&Inherited>) -> Vec<Node> {
        let mut nodes = Vec::new();
        for node in parent.children().filter(|n| n.is_element() && n.tag_name().name() == "Node") {
            let own = Inherited::of(node, inherited);
            let name = node.attribute("Name").unwrap_or_default().to_string();
            if node.attribute("Type").is_some_and(|t| t.eq_ignore_ascii_case("Container")) {
                let children = self.children(node, Some(&own));
                // Containers that held nothing but RDP and the like are left out.
                if !children.is_empty() {
                    let expanded = truthy(node.attribute("Expanded"));
                    nodes.push(Node::Folder(Folder { name, expanded, children }));
                }
            } else if let Some(host) = self.connection(node, name, own) {
                nodes.push(Node::Host(host));
            }
        }
        nodes
    }

    fn connection(&mut self, node: roxmltree::Node, name: String, own: Inherited) -> Option<Host> {
        let protocol = own.protocol.to_ascii_uppercase();
        if !matches!(protocol.as_str(), "SSH2" | "SSH1" | "SSH") {
            let protocol = if own.protocol.is_empty() { "unknown".to_string() } else { own.protocol };
            *self.out.skipped.entry(protocol).or_default() += 1;
            return None;
        }
        let address = node.attribute("Hostname").unwrap_or_default().trim();
        let host = Host {
            id: new_id(),
            host: if address.is_empty() { name.trim().to_string() } else { address.to_string() },
            name,
            port: own.port.trim().parse().ok().filter(|p| *p != 0).unwrap_or(22),
            user: own.user.trim().to_string(),
            backend: Backend::default(),
            auth: Auth::Password,
            key_path: String::new(),
            extra_args: own.ssh_options.trim().to_string(),
            description: own.description.replace(['\r', '\n'], " ").trim().to_string(),
            has_secret: false,
        };
        if !own.password.is_empty() {
            let key = self.key;
            let plain = self
                .seen
                .entry(own.password.clone())
                .or_insert_with(|| key.and_then(|(scheme, password)| decrypt(scheme, &own.password, password)));
            match plain {
                Some(password) if !password.is_empty() => {
                    let secret = Secret { password: password.clone(), passphrase: String::new() };
                    self.out.secrets.insert(host.id.clone(), secret);
                }
                Some(_) => {}
                None => self.out.unreadable += 1,
            }
        }
        self.out.hosts += 1;
        Some(host)
    }
}

/// Read an mRemoteNG connections file. `password` is mRemoteNG's master
/// password; leave it empty when none was set there.
pub fn import(text: &str, password: &str) -> Result<Imported> {
    let text = text.trim_start_matches('\u{feff}').trim();
    // The given password first, then the built-in one.
    let candidates: Vec<&str> =
        [password, DEFAULT_PASSWORD].into_iter().filter(|p| !p.is_empty()).collect();
    let locked = || {
        if password.is_empty() {
            anyhow!("this mRemoteNG file is protected with a master password: enter it as file password")
        } else {
            anyhow!("wrong mRemoteNG master password")
        }
    };

    // Very old "fully encrypted" files are one base64 blob, XML and all.
    let whole;
    let text = if text.starts_with('<') {
        text
    } else {
        whole = candidates
            .iter()
            .find_map(|p| decrypt(Scheme::Legacy, text, p).filter(|xml| xml.trim_start().starts_with('<')));
        match &whole {
            Some(xml) => xml.trim_start_matches('\u{feff}').trim(),
            None if STANDARD.decode(text).is_ok() => return Err(locked()),
            None => bail!("this is not an mRemoteNG connections file"),
        }
    };

    let doc = roxmltree::Document::parse(text).map_err(|e| anyhow!("not a readable XML file ({e})"))?;
    let root = doc.root_element();
    if root.tag_name().name() != "Connections" {
        bail!("this is not an mRemoteNG connections file (it starts with <{}>)", root.tag_name().name());
    }

    let modern = root.attribute("EncryptionEngine").is_some() || root.attribute("BlockCipherMode").is_some();
    let engine = root.attribute("EncryptionEngine").unwrap_or("AES");
    let mode = root.attribute("BlockCipherMode").unwrap_or("GCM");
    let scheme = if !modern {
        Some(Scheme::Legacy)
    } else if engine.eq_ignore_ascii_case("AES") && mode.eq_ignore_ascii_case("GCM") {
        let iterations = root.attribute("KdfIterations").and_then(|n| n.trim().parse().ok()).unwrap_or(1000);
        Some(Scheme::Gcm(iterations))
    } else {
        None
    };
    let full = truthy(root.attribute("FullFileEncryption"));
    let unsupported = || {
        anyhow!(
            "this file is encrypted with {engine}/{mode}; Alis reads AES/GCM only \
             (mRemoteNG: Tools > Options > Security, then save the connections again)"
        )
    };

    // Which password opens it? The `Protected` attribute tells.
    let mut key: Option<(Scheme, &str)> = None;
    if let Some(scheme) = scheme {
        let protected = root.attribute("Protected").unwrap_or_default();
        let opens = |p: &&str| decrypt(scheme, protected, p).is_some_and(|plain| MARKERS.contains(&plain.as_str()));
        key = match candidates.iter().copied().find(|p| opens(p)) {
            Some(found) => Some((scheme, found)),
            None if protected.trim().is_empty() => candidates.first().map(|p| (scheme, *p)),
            None => return Err(locked()),
        };
    }

    let mut reader = Reader {
        key,
        seen: HashMap::new(),
        out: Imported {
            nodes: Vec::new(),
            secrets: HashMap::new(),
            hosts: 0,
            skipped: BTreeMap::new(),
            unreadable: 0,
        },
    };
    let has_nodes = root.children().any(|n| n.is_element());
    let blob = root.text().unwrap_or_default().trim();
    if has_nodes || !(full || !blob.is_empty()) {
        reader.out.nodes = reader.children(root, None);
    } else {
        // Everything below the root element is one encrypted blob.
        let (scheme, password) = key.ok_or_else(unsupported)?;
        let inner = decrypt(scheme, blob, password).ok_or_else(locked)?;
        let wrapped = format!("<Connections>{}</Connections>", inner.trim_start_matches('\u{feff}'));
        let inner_doc = roxmltree::Document::parse(&wrapped).context("the decrypted connections are not readable")?;
        reader.out.nodes = reader.children(inner_doc.root_element(), None);
    }

    let out = reader.out;
    if out.hosts == 0 {
        let skipped = out.skipped_text();
        if skipped.is_empty() {
            bail!("no connections in this file");
        }
        bail!("no SSH connections in this file (it has: {skipped})");
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use aes_gcm::aead::Aead;

    /// Encrypt the way mRemoteNG does (fixed salt and nonce: test only).
    fn seal(plain: &str, password: &str, iterations: u32) -> String {
        let salt = [7u8; 16];
        let nonce = [9u8; 16];
        let mut key = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(&password_bytes(password), &salt, iterations, &mut key);
        let sealed = Gcm::new(&key.into())
            .encrypt(&nonce.into(), Payload { msg: plain.as_bytes(), aad: &salt })
            .unwrap();
        STANDARD.encode([&salt[..], &nonce[..], &sealed[..]].concat())
    }

    /// Values taken from the sample files in mRemoteNG's own test suite.
    #[test]
    fn decrypts_what_mremoteng_wrote() {
        let gcm = Scheme::Gcm(1000);
        let v26 = "8LmIO3+MWBY0zTmfjfOEdCGxhTAwnlohb1veTGNZFt6lAYvY2UOzWyjVzkx6V93smpbP0ZOuexN15u7rvwJEjawC";
        assert_eq!(decrypt(gcm, v26, "mR3m").as_deref(), Some("ThisIsNotProtected"));
        assert_eq!(decrypt(gcm, v26, "wrong"), None);
        assert_eq!(decrypt(Scheme::Gcm(999), v26, "mR3m"), None);

        let v26_5k = "Z1IOT8h7neJ5V7es5Iv63A2WsDG6QWl10F/Rb9ljKxvCseEITty1BfMNgiaVPfm7w61uabQKqu2waDCXUpLo1OZW";
        assert_eq!(decrypt(Scheme::Gcm(5000), v26_5k, "mR3m").as_deref(), Some("ThisIsNotProtected"));

        let v26_custom = "e/T6ajrPtNNlHreSeD4QBqToTuiqtNACKiPJv7vU+l6TWCu9JNsmL+Y8lJ4aTl5YVcstXpQjxsZ9i8+YV4Gs";
        assert_eq!(decrypt(gcm, v26_custom, "Password").as_deref(), Some("ThisIsProtected"));
        assert_eq!(decrypt(gcm, v26_custom, "mR3m"), None);

        let v25 = "95syzRuZ4mRxpNkZQzoyX8SDpQXLyMq3GncO8o4SyTBoYvn3TAWgn05ZEU2DrjkM";
        assert_eq!(decrypt(Scheme::Legacy, v25, "mR3m").as_deref(), Some("ThisIsNotProtected"));
        assert_ne!(decrypt(Scheme::Legacy, v25, "wrong").as_deref(), Some("ThisIsNotProtected"));

        // Our own test encryption agrees with theirs.
        assert_eq!(decrypt(gcm, &seal("round trip \u{fc}", "mR3m", 1000), "mR3m").as_deref(), Some("round trip \u{fc}"));
    }

    /// A connections file as mRemoteNG writes it, and the same fully encrypted.
    pub(crate) fn sample(master: &str, iterations: u32) -> (String, String) {
        let protected = seal(if master == "mR3m" { MARKERS[0] } else { MARKERS[1] }, master, iterations);
        let pw = |p: &str| seal(p, master, iterations);
        let nodes = format!(
            r#"<Node Name="Production" Type="Container" Expanded="True" Descr="prod boxes" Username="deploy" Password="{folder_pw}" Hostname="" Protocol="SSH2" Port="2222">
    <Node Name="web1" Type="Connection" Descr="front end" Username="root" Password="{web_pw}" Hostname="10.0.0.1" Protocol="SSH2" Port="22" InheritUsername="False" InheritPassword="False" />
    <Node Name="web2" Type="Connection" Descr="" Username="ignored" Password="" Hostname="10.0.0.2" Protocol="RDP" Port="3389" InheritUsername="True" InheritPassword="True" InheritPort="True" InheritProtocol="True" InheritDescription="True" />
    <Node Name="desktop" Type="Connection" Username="admin" Password="{web_pw}" Hostname="10.0.0.9" Protocol="RDP" Port="3389" />
    <Node Name="Windows" Type="Container" Expanded="False" Protocol="RDP">
        <Node Name="dc1" Type="Connection" Hostname="10.0.1.1" Protocol="RDP" Port="3389" />
        <Node Name="vnc box" Type="Connection" Hostname="10.0.1.2" Protocol="VNC" Port="5900" />
    </Node>
    <Node Name="Lab" Type="Container" Expanded="False" Username="lab" Protocol="SSH2" Port="22">
        <Node Name="old-router" Type="Connection" Hostname="" Protocol="SSH1" Port="0" Username="" Password="" InheritUsername="True" SSHOptions="-o KexAlgorithms=+diffie-hellman-group1-sha1" />
    </Node>
</Node>
<Node Name="jump &amp; &quot;bastion&quot;" Type="Connection" Hostname="bastion.example.org" Protocol="SSH2" Port="22" Username="me" Password="" InheritPassword="True" />"#,
            folder_pw = pw("folder-secret"),
            web_pw = pw("web1-secret \u{131}"),
        );
        let plain = format!(
            "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<mrng:Connections xmlns:mrng=\"http://mremoteng.org\" \
             Name=\"Connections\" Export=\"false\" EncryptionEngine=\"AES\" BlockCipherMode=\"GCM\" \
             KdfIterations=\"{iterations}\" FullFileEncryption=\"false\" Protected=\"{protected}\" ConfVersion=\"2.7\">\n\
             {nodes}\n</mrng:Connections>"
        );
        let full = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<mrng:Connections xmlns:mrng=\"http://mremoteng.org\" \
             Name=\"Connections\" Export=\"false\" EncryptionEngine=\"AES\" BlockCipherMode=\"GCM\" \
             KdfIterations=\"{iterations}\" FullFileEncryption=\"true\" Protected=\"{protected}\" ConfVersion=\"2.7\">\
             {}</mrng:Connections>",
            seal(&nodes, master, iterations)
        );
        (plain, full)
    }

    fn outline(nodes: &[Node], depth: usize, out: &mut Vec<String>) {
        for node in nodes {
            match node {
                Node::Folder(f) => {
                    out.push(format!("{}[{}]{}", "  ".repeat(depth), f.name, if f.expanded { "" } else { " folded" }));
                    outline(&f.children, depth + 1, out);
                }
                Node::Host(h) => out.push(format!("{}{} = {}@{}:{}", "  ".repeat(depth), h.name, h.user, h.host, h.port)),
                Node::Preset(_) => unreachable!(),
            }
        }
    }

    fn check(got: &Imported) {
        let mut lines = Vec::new();
        outline(&got.nodes, 0, &mut lines);
        assert_eq!(
            lines,
            [
                "[Production]",
                "  web1 = root@10.0.0.1:22",
                // Everything inherited from the container, the protocol included.
                "  web2 = deploy@10.0.0.2:2222",
                "  [Lab] folded",
                "    old-router = lab@old-router:22",
                "jump & \"bastion\" = me@bastion.example.org:22",
            ]
        );
        assert_eq!(got.hosts, 4);
        assert_eq!(got.skipped_text(), "RDP 2, VNC 1");
        assert_eq!(got.unreadable, 0);
        let mut hosts = Vec::new();
        let mut nodes = got.nodes.clone();
        crate::config::each_host_mut(&mut nodes, &mut |h| hosts.push(h.clone()));
        let secret = |name: &str| {
            let host = hosts.iter().find(|h| h.name == name).unwrap();
            got.secrets.get(&host.id).map(|s| s.password.clone())
        };
        assert_eq!(secret("web1").as_deref(), Some("web1-secret \u{131}"));
        assert_eq!(secret("web2").as_deref(), Some("folder-secret"));
        assert_eq!(secret("old-router"), None);
        assert_eq!(secret("jump & \"bastion\""), None, "nothing to inherit at the top level");
        assert_eq!(got.secrets.len(), 2);
        let web1 = hosts.iter().find(|h| h.name == "web1").unwrap();
        assert_eq!((web1.description.as_str(), web1.auth), ("front end", Auth::Password));
        let web2 = hosts.iter().find(|h| h.name == "web2").unwrap();
        assert_eq!(web2.description, "prod boxes");
        let router = hosts.iter().find(|h| h.name == "old-router").unwrap();
        assert_eq!(router.extra_args, "-o KexAlgorithms=+diffie-hellman-group1-sha1");
        let ids: std::collections::HashSet<&String> = hosts.iter().map(|h| &h.id).collect();
        assert_eq!(ids.len(), 4, "every host gets its own id");
    }

    #[test]
    fn reads_the_tree_with_inheritance_and_passwords() {
        let (plain, full) = sample("mR3m", 1000);
        assert!(looks_like(&plain) && looks_like(&full));
        assert!(!looks_like("{\"alis_export\": 1}"));
        check(&import(&plain, "").unwrap());
        check(&import(&full, "").unwrap());
        // A password typed in although the file has none does no harm.
        check(&import(&plain, "something").unwrap());
        assert!(import(&plain, "").unwrap().note().contains("skipped 3 that are not SSH (RDP 2, VNC 1)"));
    }

    #[test]
    fn master_password_is_needed_and_checked() {
        let (plain, full) = sample("s3cr\u{e9}t master", 3000);
        for file in [&plain, &full] {
            let err = |r: Result<Imported>| format!("{:#}", r.err().unwrap());
            assert!(err(import(file, "")).contains("protected with a master password"));
            assert!(err(import(file, "nope")).contains("wrong mRemoteNG master password"));
            check(&import(file, "s3cr\u{e9}t master").unwrap());
        }
    }

    #[test]
    fn odd_files() {
        let err = |text: &str| format!("{:#}", import(text, "").err().unwrap());
        assert!(err("<html><body/></html>").contains("not an mRemoteNG connections file"));
        assert!(err("just some text").contains("not an mRemoteNG connections file"));
        assert!(err("<Connections ConfVersion=\"2.6\"").contains("not a readable XML file"));
        let only_rdp = "<Connections ConfVersion=\"2.5\" Protected=\"\">\
                        <Node Name=\"a\" Type=\"Connection\" Hostname=\"h\" Protocol=\"RDP\"/></Connections>";
        assert!(err(only_rdp).contains("no SSH connections in this file (it has: RDP 1)"));
        assert!(err("<Connections ConfVersion=\"2.6\"/>").contains("no connections"));

        // Another cipher: the connections come in, the passwords cannot.
        let twofish = "<Connections EncryptionEngine=\"Twofish\" BlockCipherMode=\"EAX\" KdfIterations=\"1000\" \
                       FullFileEncryption=\"False\" Protected=\"AAAA\" ConfVersion=\"2.6\">\
                       <Node Name=\"a\" Type=\"Connection\" Hostname=\"h\" Protocol=\"SSH2\" Port=\"22\" Password=\"AAAA\"/>\
                       </Connections>";
        let got = import(twofish, "").unwrap();
        assert_eq!((got.hosts, got.secrets.len(), got.unreadable), (1, 0, 1));
        assert!(got.note().contains("1 password(s) could not be decrypted"));
        let twofish_full = twofish.replace("FullFileEncryption=\"False\"", "FullFileEncryption=\"True\"");
        let twofish_full = twofish_full.replace("<Node Name=\"a\" Type=\"Connection\" Hostname=\"h\" Protocol=\"SSH2\" Port=\"22\" Password=\"AAAA\"/>", "QUJDRA==");
        assert!(err(&twofish_full).contains("Twofish/EAX"));
    }
}
