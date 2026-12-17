//! Server addresses typed into the path bar, like `sftp://mike@nas/srv` or `smb://nas/photos`,
//! and the servers connected to recently.
//!
//! An address becomes what GVfs calls a mount spec: the kind of mount and keys like the host
//! and user. It's worked out the way GVfs's own clients do it, so a share connected here is the
//! same share another app connects to, and GVfs finds it already connected.
//!
//! Recent servers are kept in `$XDG_STATE_HOME/gannet/servers`, newest first, one address a
//! line. Passwords are never in an address kept or shown: GVfs asks for them, and keeps them in
//! the keyring when asked to.

use std::io;
use std::path::Path;

/// How many recent servers are kept.
pub const LIMIT: usize = 10;

/// A server address, ready to give GVfs.
#[derive(Clone, Debug, PartialEq)]
pub struct Address {
    /// The address as typed, without any password: what's shown and remembered.
    pub uri: String,
    /// Its scheme, in lower case, as typed: `sftp`, `ssh`, `smb`…
    pub scheme: String,
    /// The server's name, as it's shown in questions about it.
    pub host: String,
    /// GVfs's mount spec: its `type`, and keys like `host`, `user` and `port`, sorted by key.
    pub spec: Vec<(String, String)>,
    /// The path on the server, from `/`.
    pub path: Vec<u8>,
}

/// The schemes Gannet connects to. Each needs a GVfs backend, named by the package that has it
/// on Arch and aliasOS. `ssh` is GVfs's other name for `sftp`.
const SCHEMES: [(&str, &str); 8] = [
    ("sftp", "gvfs"),
    ("ssh", "gvfs"),
    ("ftp", "gvfs"),
    ("ftps", "gvfs"),
    ("smb", "gvfs-smb"),
    ("dav", "gvfs-dnssd"),
    ("davs", "gvfs-dnssd"),
    ("nfs", "gvfs-nfs"),
];

impl Address {
    /// The package with GVfs's backend for this kind of server.
    pub fn package(&self) -> &'static str {
        SCHEMES
            .iter()
            .find(|(s, _)| *s == self.scheme)
            .map_or("gvfs", |(_, p)| p)
    }

    /// The kind of mount, as GVfs names it, like `sftp` or `smb-share`.
    pub fn kind(&self) -> &str {
        self.spec
            .iter()
            .find(|(k, _)| k == "type")
            .map_or("", |(_, v)| v.as_str())
    }
}

/// The scheme of something typed, if it starts like an address does (`name://`). A path never
/// does: it starts with `/` or `~`.
pub fn scheme_of(text: &str) -> Option<&str> {
    let (scheme, _) = text.split_once("://")?;
    let mut chars = scheme.chars();
    (chars.next()?.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
    .then_some(scheme)
}

/// Decodes percent-escapes as GLib's `g_uri_unescape_segment` does: a broken escape, an escaped
/// zero byte, or an escaped one of `illegal`, makes the whole thing invalid.
fn unescape(text: &str, illegal: &[u8]) -> Option<Vec<u8>> {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = |c: u8| (c as char).to_digit(16);
            let byte = (hex(*b.get(i + 1)?)? * 16 + hex(*b.get(i + 2)?)?) as u8;
            if byte == 0 || illegal.contains(&byte) {
                return None;
            }
            out.push(byte);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

fn utf8(b: Vec<u8>) -> Option<String> {
    String::from_utf8(b).ok()
}

/// An address's parts, decoded as GVfs's `g_vfs_decode_uri` does.
struct Parts {
    user: Option<String>,
    host: String,
    port: Option<u32>,
    path: Vec<u8>,
    query: Option<String>,
    fragment: Option<String>,
    /// Where a password typed after the user is, in the text, to leave out of `uri`.
    password: Option<std::ops::Range<usize>>,
}

fn split(text: &str, scheme: &str) -> Result<Parts, String> {
    let start = scheme.len() + 3;
    let rest = &text[start..];
    // Query and fragment first, as GVfs does: a `?` or `#` in a name has to be escaped.
    let (hier, query, fragment) = match rest.split_once('?') {
        Some((h, q)) => match q.split_once('#') {
            Some((q, f)) => (h, Some(q), Some(f)),
            None => (h, Some(q), None),
        },
        None => match rest.split_once('#') {
            Some((h, f)) => (h, None, Some(f)),
            None => (rest, None, None),
        },
    };
    let authority_end = hier.find('/').unwrap_or(hier.len());
    let authority = &hier[..authority_end];
    // A password with an unescaped `/`, `?` or `#` in it ends the server's name early, leaving
    // the rest of the password and the `@` after it in the next part of the address. Said
    // without repeating any of it, and never connected to, shown or kept. An `@` further on, as
    // in `nas:2222/home/me@example.org.txt`, is a name in a path.
    let next = rest[authority_end.min(rest.len())..].get(1..).unwrap_or("");
    let next = &next[..next.find(['/', '?', '#']).unwrap_or(next.len())];
    if !authority.contains('@')
        && !authority.starts_with('[')
        && authority.contains(':')
        && next.contains('@')
    {
        return Err("A password in an address can't have /, ? or # in it. Leave the password out, and Gannet asks for it".into());
    }
    // The last `@`, so one in a user name that should have been escaped still works.
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
        None => (None, authority),
    };
    let mut password = None;
    let user = match userinfo {
        Some(u) => {
            // Anything after a `:` is a password, which is never kept.
            let (name, pw) = match u.find(':') {
                Some(c) => (&u[..c], Some(c)),
                None => (u, None),
            };
            if let Some(c) = pw {
                password = Some(start + c..start + u.len());
            }
            Some(
                utf8(unescape(name, b"").ok_or("The user name in that address isn't valid")?)
                    .ok_or("The user name in that address isn't valid")?,
            )
        }
        None => None,
    };
    // A bracketed IPv6 address keeps its colons.
    let (host, port) = if hostport.starts_with('[') {
        let close = hostport
            .find(']')
            .ok_or("That address has a `[` with no `]`")?;
        let after = &hostport[close + 1..];
        if !after.is_empty() && !after.starts_with(':') {
            return Err("The port in that address needs a : before it".into());
        }
        (hostport[..=close].to_string(), after.strip_prefix(':'))
    } else {
        match hostport.split_once(':') {
            Some((h, p)) => (
                utf8(unescape(h, b"").ok_or("The server name in that address isn't valid")?)
                    .ok_or("The server name in that address isn't valid")?,
                Some(p),
            ),
            None => (
                utf8(unescape(hostport, b"").ok_or("The server name in that address isn't valid")?)
                    .ok_or("The server name in that address isn't valid")?,
                None,
            ),
        }
    };
    let port = match port {
        Some(p) => Some(
            p.parse::<u32>()
                .ok()
                .filter(|&n| n > 0 && n < 65536)
                .ok_or("The port in that address isn't a number from 1 to 65535")?,
        ),
        None => None,
    };
    let path =
        unescape(&hier[authority_end..], b"/").ok_or("The path in that address isn't valid")?;
    Ok(Parts {
        user: user.filter(|u| !u.is_empty()),
        host,
        port,
        path,
        query: query.map(String::from),
        fragment: fragment.map(String::from),
        password,
    })
}

/// GVfs folds SMB names to one case, so `NAS` and `nas` are the same server.
fn fold(s: &str) -> String {
    s.to_lowercase()
}

/// Reads an address typed into the path bar. `None` if it isn't one (a path, or a `file:` URI,
/// which is a path too); otherwise the address, or why Gannet can't connect to it.
pub fn parse(text: &str) -> Option<Result<Address, String>> {
    let text = text.trim();
    let typed = scheme_of(text)?;
    let scheme = typed.to_ascii_lowercase();
    if scheme == "file" {
        return None;
    }
    Some(address(text, &scheme))
}

fn address(text: &str, scheme: &str) -> Result<Address, String> {
    if !SCHEMES.iter().any(|(s, _)| *s == scheme) {
        return Err(format!(
            "Gannet can't connect to {scheme}:// addresses. Try sftp://, smb://, ftp://, dav:// or nfs://"
        ));
    }
    let p = split(text, scheme)?;
    if p.host.is_empty() || p.host == "[]" {
        return Err(format!("Add the server's name after {scheme}://"));
    }
    let mut uri = format!("{scheme}://{}", &text[scheme.len() + 3..]);
    if let Some(r) = &p.password {
        uri.replace_range(r.clone(), "");
    }
    let mut spec: Vec<(String, String)> = Vec::new();
    let mut set = |k: &str, v: String| spec.push((k.to_string(), v));
    let mut path = p.path.clone();
    match scheme {
        "smb" => {
            // smb://server/share/path: a share and a path in it. smb://server alone lists its shares.
            let trimmed = p
                .path
                .iter()
                .position(|&b| b != b'/')
                .map_or(&[][..], |i| &p.path[i..]);
            let share_end = trimmed
                .iter()
                .position(|&b| b == b'/')
                .unwrap_or(trimmed.len());
            let (share, rest) = trimmed.split_at(share_end);
            let rest_start = rest.iter().position(|&b| b != b'/').unwrap_or(rest.len());
            let rest = &rest[rest_start..];
            set("server", fold(&p.host));
            if share.is_empty() {
                set("type", "smb-server".into());
                path = b"/".to_vec();
            } else if let Some(hidden) = share.strip_prefix(b"._").filter(|_| rest.is_empty()) {
                // GVfs's way of naming a share as an item of the server.
                set("type", "smb-server".into());
                path = [
                    b"/".as_slice(),
                    fold(&String::from_utf8_lossy(hidden)).as_bytes(),
                ]
                .concat();
            } else {
                set("type", "smb-share".into());
                set("share", fold(&String::from_utf8_lossy(share)));
                path = [b"/".as_slice(), rest].concat();
            }
            if let Some(port) = p.port.filter(|&n| n != 445) {
                set("port", port.to_string());
            }
            if let Some(u) = &p.user {
                // DOMAIN;user
                match u.split_once(';') {
                    Some((domain, user)) => {
                        if !domain.is_empty() {
                            set("domain", domain.to_string());
                        }
                        if !user.is_empty() {
                            set("user", user.to_string());
                        }
                    }
                    None => set("user", u.clone()),
                }
            }
        }
        "dav" | "davs" => {
            let ssl = scheme == "davs";
            set("type", "dav".into());
            set("ssl", if ssl { "true" } else { "false" }.into());
            set("host", p.host.clone());
            if let Some(u) = &p.user {
                set("user", u.clone());
            }
            if let Some(port) = p.port.filter(|&n| n != if ssl { 443 } else { 80 }) {
                set("port", port.to_string());
            }
        }
        _ => {
            // As GVfs's .mount files say: sftp (ssh) and ftp (ftps) servers are internet hosts
            // named in any case, with default ports 22 and 21. NFS has neither.
            let (kind, default_port, inet) = match scheme {
                "sftp" | "ssh" => ("sftp", Some(22), true),
                "ftp" => ("ftp", Some(21), true),
                "ftps" => ("ftps", Some(21), true),
                _ => ("nfs", None, false),
            };
            set("type", kind.into());
            let host = if inet {
                p.host.to_lowercase()
            } else {
                p.host.clone()
            };
            let host = host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .map_or(host.clone(), String::from);
            set("host", host);
            if let Some(u) = &p.user {
                set("user", u.clone());
            }
            if let Some(port) = p.port.filter(|&n| Some(n) != default_port) {
                set("port", port.to_string());
            }
            if let Some(q) = p.query.filter(|q| !q.is_empty()) {
                set("query", q);
            }
            if let Some(f) = p.fragment.filter(|f| !f.is_empty()) {
                set("fragment", f);
            }
        }
    }
    if path.is_empty() {
        path = b"/".to_vec();
    }
    spec.sort();
    let host = p
        .host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    Ok(Address {
        uri,
        scheme: scheme.to_string(),
        host,
        spec,
        path,
    })
}

/// The recent servers kept in `file`, newest first. A missing or unreadable file has none.
pub fn read(file: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for line in text.lines().map(str::trim) {
        // Only addresses that still read as servers, and never one with a password in it.
        let ok = matches!(parse(line), Some(Ok(a)) if a.uri == line);
        if ok && !out.iter().any(|s| s == line) && out.len() < LIMIT {
            out.push(line.to_string());
        }
    }
    out
}

fn write(file: &Path, list: &[String]) -> io::Result<()> {
    let mut text = list.join("\n");
    text.push('\n');
    crate::bookmarks::save(file, text.as_bytes())
}

/// Puts a server at the top of the recent ones, keeping the newest `LIMIT`. Only the address
/// without a password is kept.
pub fn remember(file: &Path, address: &Address) -> io::Result<()> {
    let mut list = read(file);
    list.retain(|s| *s != address.uri);
    list.insert(0, address.uri.clone());
    list.truncate(LIMIT);
    write(file, &list)
}

/// Takes a server off the recent ones.
pub fn forget(file: &Path, uri: &str) -> io::Result<()> {
    let mut list = read(file);
    let before = list.len();
    list.retain(|s| s != uri);
    if list.len() == before {
        return Ok(());
    }
    write(file, &list)
}

/// The recent servers to offer under what's typed in the path bar, as indexes into `recent`.
/// A scheme on its own, like `sftp://`, offers every one, as Connect to Server fills that in.
/// Otherwise, those the typing starts, with or without the scheme: `nas` offers
/// `smb://nas/photos`. A path offers none, and neither does an address typed out in full.
pub fn suggestions(recent: &[String], typed: &str) -> Vec<usize> {
    let typed = typed.trim();
    if typed.is_empty() || typed.starts_with('/') || typed.starts_with('~') {
        return Vec::new();
    }
    let bare = scheme_of(typed).is_some_and(|s| typed.len() == s.len() + 3);
    let lower = typed.to_lowercase();
    recent
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            let r = r.to_lowercase();
            let after = r.split_once("://").map_or(r.as_str(), |(_, a)| a);
            bare || (r != lower && (r.starts_with(&lower) || after.starts_with(&lower)))
        })
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;

    fn spec(text: &str) -> Vec<(String, String)> {
        parse(text).unwrap().unwrap().spec
    }

    fn kv(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn paths_and_file_uris_arent_addresses() {
        for t in [
            "/home/mike",
            "~/Music",
            "relative/path",
            "file:///home/mike",
            "FILE://localhost/tmp",
            "",
            "/a://b",
        ] {
            assert_eq!(parse(t), None, "{t}");
        }
    }

    #[test]
    fn sftp_addresses_are_specs_as_gvfs_makes_them() {
        let a = parse("sftp://Mike@NAS.local/srv/photos").unwrap().unwrap();
        assert_eq!(
            a.spec,
            kv(&[("type", "sftp"), ("host", "nas.local"), ("user", "Mike")]),
            "the host in lower case, the user as typed"
        );
        assert_eq!(a.path, b"/srv/photos");
        assert_eq!(
            (a.scheme.as_str(), a.host.as_str(), a.kind(), a.package()),
            ("sftp", "NAS.local", "sftp", "gvfs")
        );
        assert_eq!(
            spec("ssh://nas:22"),
            kv(&[("type", "sftp"), ("host", "nas")]),
            "ssh is sftp, and the default port isn't said"
        );
        assert_eq!(
            spec("sftp://nas:2222/x"),
            kv(&[("type", "sftp"), ("host", "nas"), ("port", "2222")])
        );
        assert_eq!(
            spec("sftp://[fe80::1]:2200/"),
            kv(&[("type", "sftp"), ("host", "fe80::1"), ("port", "2200")]),
            "IPv6 without its brackets"
        );
        assert_eq!(
            parse("sftp://nas").unwrap().unwrap().path,
            b"/",
            "no path is the root"
        );
        assert_eq!(
            parse("sftp://nas/a%20b/c%C3%A9").unwrap().unwrap().path,
            "/a b/cé".as_bytes(),
            "escapes decoded"
        );
        assert_eq!(
            spec("SFTP://nas/"),
            kv(&[("type", "sftp"), ("host", "nas")]),
            "the scheme in any case"
        );
    }

    #[test]
    fn a_password_in_an_address_is_never_kept() {
        let a = parse("sftp://mike:hunter2@nas/srv").unwrap().unwrap();
        assert_eq!(a.uri, "sftp://mike@nas/srv");
        assert!(!format!("{a:?}").contains("hunter2"));
        assert_eq!(
            parse("  smb://dom;bob:pw@nas/photos ")
                .unwrap()
                .unwrap()
                .uri,
            "smb://dom;bob@nas/photos",
            "trimmed too"
        );
    }

    #[test]
    fn smb_addresses_name_a_share_or_a_server() {
        let a = parse("smb://NAS/Photos/2026/june").unwrap().unwrap();
        assert_eq!(
            a.spec,
            kv(&[
                ("type", "smb-share"),
                ("server", "nas"),
                ("share", "photos")
            ])
        );
        assert_eq!(a.path, b"/2026/june");
        assert_eq!(a.package(), "gvfs-smb");
        assert_eq!(parse("smb://nas/photos/").unwrap().unwrap().path, b"/");
        let server = parse("smb://nas").unwrap().unwrap();
        assert_eq!(
            (server.spec.clone(), server.path.clone()),
            (
                kv(&[("type", "smb-server"), ("server", "nas")]),
                b"/".to_vec()
            ),
            "its shares"
        );
        assert_eq!(
            spec("smb://WORK;bob@nas:1445/x"),
            kv(&[
                ("type", "smb-share"),
                ("server", "nas"),
                ("share", "x"),
                ("domain", "WORK"),
                ("user", "bob"),
                ("port", "1445")
            ])
        );
        assert_eq!(
            spec("smb://nas:445/x"),
            kv(&[("type", "smb-share"), ("server", "nas"), ("share", "x")])
        );
        assert_eq!(
            parse("smb:///x"),
            Some(Err("Add the server's name after smb://".into())),
            "no network browsing"
        );
    }

    #[test]
    fn dav_ftp_and_nfs_addresses() {
        assert_eq!(
            spec("davs://Cloud.example.org/remote.php/dav"),
            kv(&[
                ("type", "dav"),
                ("ssl", "true"),
                ("host", "Cloud.example.org")
            ])
        );
        assert_eq!(
            spec("dav://h:8080/"),
            kv(&[
                ("type", "dav"),
                ("ssl", "false"),
                ("host", "h"),
                ("port", "8080")
            ])
        );
        assert_eq!(
            spec("davs://h:443/"),
            kv(&[("type", "dav"), ("ssl", "true"), ("host", "h")])
        );
        assert_eq!(parse("dav://h/").unwrap().unwrap().package(), "gvfs-dnssd");
        assert_eq!(
            spec("ftp://anon@Files.example.org:21/pub"),
            kv(&[
                ("type", "ftp"),
                ("host", "files.example.org"),
                ("user", "anon")
            ])
        );
        assert_eq!(
            spec("ftps://h:990"),
            kv(&[("type", "ftps"), ("host", "h"), ("port", "990")])
        );
        assert_eq!(
            spec("nfs://NAS/export"),
            kv(&[("type", "nfs"), ("host", "NAS")]),
            "NFS names keep their case"
        );
        assert_eq!(
            spec("nfs://nas:2049/export"),
            kv(&[("type", "nfs"), ("host", "nas"), ("port", "2049")]),
            "no default port"
        );
    }

    #[test]
    fn addresses_gannet_cant_use_say_why() {
        assert_eq!(parse("http://example.org"), Some(Err("Gannet can't connect to http:// addresses. Try sftp://, smb://, ftp://, dav:// or nfs://".into())));
        assert_eq!(
            parse("sftp://"),
            Some(Err("Add the server's name after sftp://".into()))
        );
        assert_eq!(
            parse("sftp://nas:abc/"),
            Some(Err(
                "The port in that address isn't a number from 1 to 65535".into()
            ))
        );
        assert_eq!(
            parse("sftp://nas:0/"),
            Some(Err(
                "The port in that address isn't a number from 1 to 65535".into()
            ))
        );
        // A password with a `/`, `?` or `#` in it, unescaped, ends the server's name early: none
        // of it is said, and it isn't taken for a server called "mike".
        for text in [
            "sftp://mike:pa/ss@nas",
            "sftp://mike:12345#abc@nas",
            "sftp://mike:12?x@nas/srv",
        ] {
            let Some(Err(why)) = parse(text) else {
                panic!("taken for an address: {text}")
            };
            assert!(
                why.starts_with("A password in an address can't have"),
                "{why}"
            );
        }
        assert!(
            parse("sftp://mike@nas/srv/a@b").unwrap().is_ok(),
            "an @ in a path is fine"
        );
        assert!(parse("sftp://nas/a@b").unwrap().is_ok());
        for text in [
            "sftp://nas:2222/home/mike/me@example.org.txt",
            "ftp://files:21/pub/a@b",
            "dav://host:8080/x?email=a@b",
            "sftp://[::1]/a@b",
            "sftp://[::1]:22/a@b",
        ] {
            assert!(
                parse(text).unwrap().is_ok(),
                "an @ in a path or query after a port: {text}"
            );
        }
        assert_eq!(
            parse("sftp://[::1]2222/"),
            Some(Err("The port in that address needs a : before it".into()))
        );
        assert!(parse("sftp://[::1]:2222/").unwrap().is_ok());
        assert_eq!(
            parse("sftp://nas/a%2Fb"),
            Some(Err("The path in that address isn't valid".into())),
            "an escaped slash"
        );
        assert_eq!(
            parse("sftp://nas/a%zz"),
            Some(Err("The path in that address isn't valid".into()))
        );
        assert_eq!(
            parse("sftp://[fe80::1/"),
            Some(Err("That address has a `[` with no `]`".into()))
        );
    }

    #[test]
    fn recent_servers_are_kept_newest_first_without_passwords() {
        let s = Scratch::new();
        let file = s.path().join("state/gannet/servers");
        assert_eq!(read(&file), Vec::<String>::new(), "none yet");
        let a = |t: &str| parse(t).unwrap().unwrap();
        remember(&file, &a("sftp://mike:pw@nas/srv")).unwrap();
        remember(&file, &a("smb://nas/photos")).unwrap();
        remember(&file, &a("sftp://mike@nas/srv")).unwrap();
        assert_eq!(
            read(&file),
            ["sftp://mike@nas/srv", "smb://nas/photos"],
            "again moves it to the top, once"
        );
        assert!(!std::fs::read_to_string(&file).unwrap().contains("pw"));
        for i in 0..12 {
            remember(&file, &a(&format!("sftp://h{i}"))).unwrap();
        }
        let list = read(&file);
        assert_eq!(
            (list.len(), list[0].as_str(), list[9].as_str()),
            (LIMIT, "sftp://h11", "sftp://h2")
        );
        forget(&file, "sftp://h5").unwrap();
        assert!(!read(&file).contains(&"sftp://h5".to_string()));
        // Anything that isn't a server address, or has a password, is left out.
        std::fs::write(
            &file,
            "/home/mike\nsftp://a:pw@b\nhttp://x\n\nsmb://nas/x\nsmb://nas/x\n",
        )
        .unwrap();
        assert_eq!(read(&file), ["smb://nas/x"]);
    }

    #[test]
    fn suggestions_follow_what_is_typed() {
        let recent: Vec<String> = [
            "sftp://mike@nas/srv",
            "smb://nas/photos",
            "sftp://web.example.org",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            suggestions(&recent, "sftp://"),
            [0, 1, 2],
            "a scheme alone offers them all"
        );
        assert_eq!(suggestions(&recent, "sftp://w"), [2]);
        assert_eq!(suggestions(&recent, "SMB://NAS"), [1], "in any case");
        assert_eq!(suggestions(&recent, "nas"), [1], "without the scheme");
        assert_eq!(suggestions(&recent, "mike@"), [0]);
        assert_eq!(
            suggestions(&recent, "smb://nas/photos"),
            Vec::<usize>::new(),
            "typed out in full"
        );
        assert_eq!(
            suggestions(&recent, "/home/mike"),
            Vec::<usize>::new(),
            "a path"
        );
        assert_eq!(suggestions(&recent, ""), Vec::<usize>::new());
    }
}
