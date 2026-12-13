//! Pure string parsing: mount sources -> share URLs, and Linux
//! `/proc/self/mountinfo`. No I/O here, so every case is unit-tested.

use std::path::{Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

/// Filesystem types that are network shares (macOS `f_fstypename`, Linux
/// mountinfo fstype).
pub(super) fn is_network_fs(fstype: &str) -> bool {
    matches!(
        fstype.to_ascii_lowercase().as_str(),
        "smbfs" | "cifs" | "smb3" | "smb2" | "afpfs" | "nfs" | "nfs4" | "webdav" | "davfs"
    )
}

/// A stable URL naming a network share, from its mount source:
/// - SMB (`smbfs`, `cifs`, `smb3`): `//[domain;][user[:pass]@]server[:port]/share[/sub]`
///   -> `smb://<server>/<share>[/sub]`;
/// - AFP (`afpfs`): same shape -> `afp://<server>/<share>`;
/// - NFS (`nfs`, `nfs4`): `server:/export` -> `nfs://<server>/export`;
/// - WebDAV (`webdav`, `davfs`): `http(s)://[user@]server[:port]/path`
///   -> `http(s)://<server>[:port]/path` (default ports dropped).
///
/// User names, passwords, SMB/AFP ports and IPv6 zone ids are dropped; the
/// server is lowercased; the share path is percent-decoded (SMB/AFP/WebDAV),
/// NFC-normalized, with no empty or trailing segments. `None` when the
/// source can't be parsed or the fs type isn't a known network type.
pub(super) fn share_url(fstype: &str, source: &str) -> Option<String> {
    match fstype.to_ascii_lowercase().as_str() {
        "smbfs" | "cifs" | "smb3" | "smb2" => unc_url("smb", source),
        "afpfs" => unc_url("afp", source),
        "nfs" | "nfs4" => nfs_url(source),
        "webdav" | "davfs" => webdav_url(source),
        _ => None,
    }
}

/// `//authority/share/...`, `scheme://authority/share/...` or
/// `\\server\share\...`.
fn unc_url(scheme: &str, source: &str) -> Option<String> {
    let source = source.trim();
    let slashed;
    let source = if source.starts_with("\\\\") {
        slashed = source.replace('\\', "/");
        slashed.as_str()
    } else {
        source
    };
    let rest =
        strip_prefix_ci(source, &format!("{scheme}://")).or_else(|| source.strip_prefix("//"))?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, _port) = host_port(authority)?;
    let share = clean_path(path, true);
    if share.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{host}/{share}"))
}

/// `server:/export/path` or `[v6addr]:/export/path`.
fn nfs_url(source: &str) -> Option<String> {
    let source = source.trim();
    let (host, path) = if let Some(rest) = source.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        (bracket_v6(inside)?, after.strip_prefix(':')?)
    } else {
        let (host, path) = source.split_once(':')?;
        if host.is_empty() || host.contains('/') {
            return None;
        }
        (host.to_ascii_lowercase(), path)
    };
    if !path.starts_with('/') {
        return None;
    }
    Some(format!("nfs://{host}/{}", clean_path(path, false)))
}

/// `http(s)://[user@]server[:port]/path`.
fn webdav_url(source: &str) -> Option<String> {
    let (scheme, rest) = source.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => "80",
        "https" => "443",
        _ => return None,
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = host_port(authority)?;
    let port = match port {
        Some(p) if p != default_port => format!(":{p}"),
        _ => String::new(),
    };
    let path = clean_path(path, true);
    if path.is_empty() {
        Some(format!("{scheme}://{host}{port}"))
    } else {
        Some(format!("{scheme}://{host}{port}/{path}"))
    }
}

/// Split `[userinfo@]host[:port]` into a normalized host (lowercase,
/// percent-decoded, IPv6 in brackets without zone id) and an optional port.
/// `None` when the host is empty or the port isn't numeric.
fn host_port(authority: &str) -> Option<(String, Option<&str>)> {
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if let Some(rest) = hostport.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':')?),
        };
        (bracket_v6(inside)?, port)
    } else if hostport.matches(':').count() > 1 {
        // A bare IPv6 address: no room for a port.
        (bracket_v6(hostport)?, None)
    } else {
        let (host, port) = match hostport.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hostport, None),
        };
        let host = percent_decode(host).to_lowercase();
        let host = host.trim_end_matches('.').to_string();
        if host.is_empty() || host.contains(['/', '[', ']']) {
            return None;
        }
        (host, port)
    };
    match port {
        Some(p) if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) => None,
        _ => Some((host, port)),
    }
}

/// `fe80::1%en0` / `fe80::1%25en0` -> `[fe80::1]`.
fn bracket_v6(inside: &str) -> Option<String> {
    let addr = inside.split('%').next().unwrap_or("");
    if addr.is_empty()
        || !addr
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
    {
        return None;
    }
    Some(format!("[{}]", addr.to_ascii_lowercase()))
}

/// Non-empty `/` segments, optionally percent-decoded, each NFC.
fn clean_path(path: &str, decode: bool) -> String {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| {
            let s = if decode {
                percent_decode(s)
            } else {
                s.to_string()
            };
            s.nfc().collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Decode `%XX` escapes. Malformed escapes stay literal; if the decoded
/// bytes aren't UTF-8 the input is returned unchanged.
pub(super) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// One line of `/proc/self/mountinfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used on Linux only
pub(super) struct MountInfoEntry {
    /// `major:minor` of the mounted filesystem.
    pub dev: (u64, u64),
    /// Path inside the filesystem that is mounted here (`/` usually; a
    /// subdirectory for bind mounts and btrfs subvolumes).
    pub fs_root: String,
    pub mount_point: PathBuf,
    pub fstype: String,
    pub source: String,
}

/// Parse `/proc/self/mountinfo`; malformed lines are skipped. Format
/// (proc(5)): `id parent major:minor root mountpoint opts [optional...] -
/// fstype source superopts`, with space, tab, newline and backslash escaped
/// as `\ooo`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used on Linux only
pub(super) fn parse_mountinfo(text: &str) -> Vec<MountInfoEntry> {
    text.lines().filter_map(parse_mountinfo_line).collect()
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used on Linux only
fn parse_mountinfo_line(line: &str) -> Option<MountInfoEntry> {
    let fields: Vec<&str> = line.split(' ').collect();
    let sep = fields.iter().position(|f| *f == "-")?;
    if sep < 6 || fields.len() < sep + 3 {
        return None;
    }
    let (major, minor) = fields[2].split_once(':')?;
    Some(MountInfoEntry {
        dev: (major.parse().ok()?, minor.parse().ok()?),
        fs_root: unescape_octal(fields[3]),
        mount_point: PathBuf::from(unescape_octal(fields[4])),
        fstype: unescape_octal(fields[sep + 1]),
        source: unescape_octal(fields[sep + 2]),
    })
}

/// Undo mountinfo's `\ooo` escapes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used on Linux only
fn unescape_octal(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 4 <= bytes.len() {
            let digits = &bytes[i + 1..i + 4];
            if digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                let v = digits
                    .iter()
                    .fold(0u32, |acc, d| acc * 8 + u32::from(d - b'0'));
                if let Ok(b) = u8::try_from(v) {
                    out.push(b);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The mount holding `path` (absolute, canonical): among mounts whose mount
/// point is a component-wise prefix of `path`, prefer one whose device
/// matches `dev`, then the longest mount point, then the latest-listed
/// (later mounts shadow earlier ones).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used on Linux only
pub(super) fn choose_mount<'a>(
    entries: &'a [MountInfoEntry],
    path: &Path,
    dev: u64,
) -> Option<&'a MountInfoEntry> {
    let dev = split_dev(dev);
    entries
        .iter()
        .enumerate()
        .filter(|(_, e)| path.starts_with(&e.mount_point))
        .max_by_key(|(i, e)| (e.dev == dev, e.mount_point.as_os_str().len(), *i))
        .map(|(_, e)| e)
}

/// Linux `dev_t` -> `(major, minor)` (glibc encoding).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used on Linux only
pub(super) fn split_dev(dev: u64) -> (u64, u64) {
    let major = ((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0x0000_0fff);
    let minor = ((dev >> 12) & 0xffff_ff00) | (dev & 0x0000_00ff);
    (major, minor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn smb(source: &str) -> Option<String> {
        share_url("smbfs", source)
    }

    #[test]
    fn smb_macos_bonjour_with_user_and_spaces() {
        assert_eq!(
            smb("//user@NAS._smb._tcp.local/Photo%20Library").as_deref(),
            Some("smb://nas._smb._tcp.local/Photo Library")
        );
    }

    #[test]
    fn smb_strips_guest_user_password_and_domain() {
        let want = Some("smb://192.168.1.10/photo".to_string());
        assert_eq!(smb("//guest:@192.168.1.10/photo"), want);
        assert_eq!(smb("//GUEST:@192.168.1.10/photo"), want);
        assert_eq!(smb("//alice:s3cr%40t@192.168.1.10/photo"), want);
        assert_eq!(smb("//WORKGROUP;alice@192.168.1.10/photo"), want);
        assert_eq!(smb("//192.168.1.10/photo"), want);
        // A user name containing '@' (escaped or not): the last '@' wins.
        assert_eq!(smb("//alice@example.com@192.168.1.10/photo"), want);
    }

    #[test]
    fn smb_same_share_different_spellings_agree() {
        let a = smb("//Alice@NAS.local/Photos");
        let b = smb("//bob:pw@nas.LOCAL:445/Photos/");
        let c = share_url("cifs", "//nas.local/Photos");
        let d = share_url("SMBFS", "smb://nas.local./Photos");
        assert_eq!(a.as_deref(), Some("smb://nas.local/Photos"));
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(a, d);
    }

    #[test]
    fn smb_ports_are_dropped() {
        assert_eq!(smb("//nas:445/x").as_deref(), Some("smb://nas/x"));
        assert_eq!(smb("//nas:10445/x").as_deref(), Some("smb://nas/x"));
        assert_eq!(smb("//nas:/x"), None, "empty port");
        assert_eq!(smb("//nas:abc/x"), None, "non-numeric port");
    }

    #[test]
    fn smb_ipv6() {
        assert_eq!(
            smb("//user@[FE80::1%25en0]:445/share").as_deref(),
            Some("smb://[fe80::1]/share")
        );
        assert_eq!(
            smb("//[fd00::1]/share").as_deref(),
            Some("smb://[fd00::1]/share")
        );
        assert_eq!(
            smb("//[fd00::1%en0]/share").as_deref(),
            Some("smb://[fd00::1]/share")
        );
        assert_eq!(
            smb("//fd00::1/share").as_deref(),
            Some("smb://[fd00::1]/share")
        );
        assert_eq!(
            smb("//[::ffff:192.168.1.2]/s").as_deref(),
            Some("smb://[::ffff:192.168.1.2]/s")
        );
        assert_eq!(smb("//[]/share"), None);
        assert_eq!(smb("//[fd00::1/share"), None, "unclosed bracket");
        assert_eq!(smb("//[fd00::1]x/share"), None, "junk after bracket");
        assert_eq!(smb("//[zz::1]/share"), None, "not an address");
    }

    #[test]
    fn smb_nested_share_paths() {
        assert_eq!(
            smb("//nas/photo/2024/Trips/").as_deref(),
            Some("smb://nas/photo/2024/Trips")
        );
        assert_eq!(
            smb("//nas//photo///2024").as_deref(),
            Some("smb://nas/photo/2024")
        );
    }

    #[test]
    fn smb_percent_encoding() {
        assert_eq!(smb("//nas/Caf%C3%A9").as_deref(), Some("smb://nas/Café"));
        // NFD (e + combining acute) normalizes to the same NFC share.
        assert_eq!(smb("//nas/Cafe%CC%81"), smb("//nas/Caf%C3%A9"));
        assert_eq!(smb("//nas/100%25").as_deref(), Some("smb://nas/100%"));
        assert_eq!(
            smb("//nas/50%zz").as_deref(),
            Some("smb://nas/50%zz"),
            "malformed escape stays"
        );
        assert_eq!(
            smb("//nas/a%2").as_deref(),
            Some("smb://nas/a%2"),
            "truncated escape stays"
        );
        assert_eq!(smb("//nas/a%").as_deref(), Some("smb://nas/a%"));
        assert_eq!(
            smb("//nas/%FF").as_deref(),
            Some("smb://nas/%FF"),
            "non-UTF-8 stays encoded"
        );
        assert_eq!(smb("//NAS%2Dname/x").as_deref(), Some("smb://nas-name/x"));
    }

    #[test]
    fn smb_backslash_unc() {
        assert_eq!(
            share_url("cifs", r"\\NAS\Photo\sub").as_deref(),
            Some("smb://nas/Photo/sub")
        );
    }

    #[test]
    fn smb_rejects_garbage() {
        for bad in [
            "",
            "//",
            "//nas",
            "//nas/",
            "//@/x",
            "//user@/x",
            "nas/share",
            "/dev/disk3s1",
            "garbage",
            "http://nas/x",
        ] {
            assert_eq!(smb(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn afp_sources() {
        assert_eq!(
            share_url(
                "afpfs",
                "//user;AUTH=No%20User%20Authent@Server.local/Share"
            )
            .as_deref(),
            Some("afp://server.local/Share")
        );
        assert_eq!(
            share_url("afpfs", "afp://Server/Share%20One").as_deref(),
            Some("afp://server/Share One")
        );
        assert_eq!(share_url("afpfs", "//server"), None);
    }

    #[test]
    fn nfs_sources() {
        assert_eq!(
            share_url("nfs", "nas:/volume1/photo").as_deref(),
            Some("nfs://nas/volume1/photo")
        );
        assert_eq!(
            share_url("nfs4", "NAS.local:/export/").as_deref(),
            Some("nfs://nas.local/export")
        );
        assert_eq!(
            share_url("nfs", "192.168.1.5:/volume1/My Photos").as_deref(),
            Some("nfs://192.168.1.5/volume1/My Photos")
        );
        assert_eq!(
            share_url("nfs", "[FD00::1]:/export").as_deref(),
            Some("nfs://[fd00::1]/export")
        );
        assert_eq!(share_url("nfs", "nas:/").as_deref(), Some("nfs://nas/"));
        // NFS sources are raw paths: no percent-decoding.
        assert_eq!(
            share_url("nfs", "nas:/a%20b").as_deref(),
            Some("nfs://nas/a%20b")
        );
        for bad in [
            "",
            "nas",
            "nas:",
            "nas:relative",
            ":/export",
            "/dev/sda1",
            "[fd00::1]/export",
            "[fd00::1:/x",
            "a/b:/x",
        ] {
            assert_eq!(share_url("nfs", bad), None, "{bad:?}");
        }
    }

    #[test]
    fn webdav_sources() {
        assert_eq!(
            share_url(
                "webdav",
                "https://User@Dav.Example.com:8443/remote.php/dav/"
            )
            .as_deref(),
            Some("https://dav.example.com:8443/remote.php/dav")
        );
        assert_eq!(
            share_url("webdav", "https://dav.example.com:443/x").as_deref(),
            Some("https://dav.example.com/x")
        );
        assert_eq!(
            share_url("webdav", "HTTP://Host:80").as_deref(),
            Some("http://host")
        );
        assert_eq!(share_url("webdav", "ftp://host/x"), None);
        assert_eq!(share_url("webdav", "host/x"), None);
    }

    #[test]
    fn non_network_types_have_no_url() {
        assert_eq!(share_url("apfs", "//nas/share"), None);
        assert_eq!(share_url("ext4", "/dev/sda1"), None);
        assert_eq!(share_url("", ""), None);
    }

    #[test]
    fn network_fs_types() {
        for t in [
            "smbfs", "cifs", "smb3", "afpfs", "nfs", "nfs4", "webdav", "SMBFS",
        ] {
            assert!(is_network_fs(t), "{t}");
        }
        for t in [
            "apfs", "hfs", "msdos", "exfat", "ext4", "btrfs", "tmpfs", "devfs", "autofs", "",
        ] {
            assert!(!is_network_fs(t), "{t}");
        }
    }

    #[test]
    fn percent_decode_edges() {
        assert_eq!(percent_decode(""), "");
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%4"), "%4");
        assert_eq!(percent_decode("%41"), "A");
        assert_eq!(percent_decode("%41%"), "A%");
        assert_eq!(percent_decode("a%2fb"), "a/b");
        assert_eq!(percent_decode("é%20"), "é ");
    }

    const MOUNTINFO: &str = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw,errors=remount-ro
23 22 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
40 22 253:0 / /volume1 rw,relatime shared:20 master:3 - btrfs /dev/mapper/cachedev_0 rw,space_cache
41 22 253:0 /photo /mnt/photo\\040bind rw,relatime - btrfs /dev/mapper/cachedev_0 rw
42 22 0:50 / /mnt/nas rw,relatime - cifs //192.168.1.5/Photo\\040Library rw,vers=3.0
43 22 0:51 / /mnt/nfs rw - nfs4 nas:/volume1/photo rw
garbage line
44 22 x:y / /bad rw - ext4 /dev/sdb1 rw
45 22 8:2 / /short - ext4
";

    #[test]
    fn mountinfo_parses_fields_and_escapes() {
        let entries = parse_mountinfo(MOUNTINFO);
        assert_eq!(entries.len(), 6, "{entries:#?}");
        assert_eq!(
            entries[0],
            MountInfoEntry {
                dev: (8, 1),
                fs_root: "/".into(),
                mount_point: "/".into(),
                fstype: "ext4".into(),
                source: "/dev/sda1".into(),
            }
        );
        assert_eq!(entries[2].fstype, "btrfs");
        assert_eq!(entries[2].mount_point, PathBuf::from("/volume1"));
        assert_eq!(entries[3].fs_root, "/photo");
        assert_eq!(entries[3].mount_point, PathBuf::from("/mnt/photo bind"));
        assert_eq!(entries[4].source, "//192.168.1.5/Photo Library");
        assert_eq!(
            share_url(&entries[4].fstype, &entries[4].source).as_deref(),
            Some("smb://192.168.1.5/Photo Library")
        );
        assert_eq!(
            share_url(&entries[5].fstype, &entries[5].source).as_deref(),
            Some("nfs://nas/volume1/photo")
        );
    }

    #[test]
    fn mountinfo_unescape() {
        assert_eq!(unescape_octal(r"a\040b\011c\012d\134e"), "a b\tc\nd\\e");
        assert_eq!(unescape_octal(r"trail\04"), r"trail\04");
        assert_eq!(unescape_octal(r"bad\089"), r"bad\089");
        assert_eq!(unescape_octal(r"\"), r"\");
        assert_eq!(unescape_octal(r"big\777"), r"big\777");
    }

    fn makedev(major: u64, minor: u64) -> u64 {
        ((major & 0xffff_f000) << 32)
            | ((major & 0xfff) << 8)
            | ((minor & 0xffff_ff00) << 12)
            | (minor & 0xff)
    }

    #[test]
    fn dev_split_round_trips() {
        for (ma, mi) in [
            (0, 0),
            (8, 1),
            (253, 0),
            (0, 50),
            (259, 65537),
            (4095, 255),
            (4096, 256),
        ] {
            assert_eq!(split_dev(makedev(ma, mi)), (ma, mi));
        }
    }

    #[test]
    fn choose_mount_prefers_device_then_longest() {
        let entries = parse_mountinfo(MOUNTINFO);
        let pick = |p: &str, dev: u64| {
            choose_mount(&entries, Path::new(p), dev).map(|e| e.mount_point.clone())
        };
        assert_eq!(
            pick("/volume1/photo/a.jpg", makedev(253, 0)),
            Some("/volume1".into())
        );
        assert_eq!(pick("/home/x", makedev(8, 1)), Some("/".into()));
        // Unknown device (e.g. a btrfs subvolume): longest prefix.
        assert_eq!(pick("/volume1/x", makedev(0, 99)), Some("/volume1".into()));
        // Component-wise prefix: /volume10 is not under /volume1.
        assert_eq!(pick("/volume10/x", makedev(0, 99)), Some("/".into()));
        assert_eq!(
            pick("/mnt/photo bind/y", makedev(253, 0)),
            Some("/mnt/photo bind".into())
        );
        assert_eq!(
            pick("/mnt/nas/2024", makedev(0, 50)),
            Some("/mnt/nas".into())
        );
        assert_eq!(choose_mount(&[], Path::new("/x"), 0), None);
    }
}
