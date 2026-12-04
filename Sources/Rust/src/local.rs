use crate::{Result, models::TransferRequest};
use std::{collections::BTreeMap, path::Path, sync::atomic::AtomicBool};
use unicode_normalization::UnicodeNormalization;

pub const RAW_ENCODING: &str = "Slash,Ctl,Del,Dot";
pub const LOCAL_ENCODING: &str = "--local-encoding=Slash,Ctl,Del,Dot";
pub const SMB_ENCODING: &str = "--smb-encoding=Slash,Ctl,Del,Dot";
fn raw_platform() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}
fn apply_flags(mut args: Vec<String>, flags: &[&str]) -> Vec<String> {
    let Some(boundary) = args.iter().position(|s| s == "--") else {
        return args;
    };
    let tail = args.split_off(boundary);
    args.retain(|arg| {
        !flags
            .iter()
            .any(|f| arg.split('=').next() == f.split('=').next())
    });
    args.extend(flags.iter().map(|s| s.to_string()));
    args.extend(tail);
    args
}
pub fn clone_policy_applies(req: &TransferRequest, platform: &str) -> bool {
    platform == "darwin"
        && req.source.remote.is_none()
        && req.destination.remote.is_none()
        && matches!(req.mode.as_str(), "copy" | "sync" | "move")
}
pub fn clone_arguments(args: Vec<String>, req: &TransferRequest, platform: &str) -> Vec<String> {
    if clone_policy_applies(req, platform) {
        apply_flags(args, &["--local-no-clone"])
    } else {
        args
    }
}
pub fn local_arguments(args: Vec<String>, req: &TransferRequest) -> Vec<String> {
    if !raw_platform() || req.source.remote.is_some() || req.destination.remote.is_some() {
        return args;
    }
    let args = clone_arguments(
        args,
        req,
        if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        },
    );
    apply_flags(args, &[LOCAL_ENCODING])
}
fn remote_type<'a>(types: &'a BTreeMap<String, String>, name: &str) -> Option<&'a String> {
    types.get(&name.nfc().collect::<String>()).or_else(|| {
        types
            .iter()
            .find(|(key, _)| key.nfc().eq(name.nfc()))
            .map(|(_, value)| value)
    })
}
pub fn smb_arguments(args: Vec<String>, types: &BTreeMap<String, String>) -> Vec<String> {
    smb_arguments_for(args, types, raw_platform())
}
fn smb_arguments_for(
    args: Vec<String>,
    types: &BTreeMap<String, String>,
    raw: bool,
) -> Vec<String> {
    if !raw {
        return args;
    }
    let Some(i) = args.iter().position(|a| a == "--") else {
        return args;
    };
    let bounds = &args[i + 1..];
    if !bounds.iter().any(|s| {
        !s.starts_with('/')
            && s.split_once(':')
                .is_some_and(|(name, _)| remote_type(types, name).is_some_and(|s| s == "smb"))
    }) {
        return args;
    }
    let local = bounds.iter().any(|s| s.starts_with('/'));
    let flags: &[&str] = if local {
        &[SMB_ENCODING, LOCAL_ENCODING]
    } else {
        &[SMB_ENCODING]
    };
    apply_flags(args, flags)
}
/// Characters an SMB server cannot store, paired with the private-use stand-ins that
/// macOS writes when it mounts the same share. Using the same table keeps names written
/// through a direct SMB connection identical to names written through a Finder mount.
const SMB_NAME_MAP: [(char, char); 8] = [
    ('"', '\u{f020}'),
    ('*', '\u{f021}'),
    (':', '\u{f022}'),
    ('<', '\u{f023}'),
    ('>', '\u{f024}'),
    ('?', '\u{f025}'),
    ('\\', '\u{f026}'),
    ('|', '\u{f027}'),
];
const SMB_TRAILING_SPACE: char = '\u{f028}';
const SMB_TRAILING_PERIOD: char = '\u{f029}';
pub const NAME_TRANSFORM: &str = "--name-transform";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmbNames {
    /// The destination is a direct SMB connection: store stand-ins there.
    ToServer,
    /// The source is a direct SMB connection and the destination is a local folder:
    /// restore the original characters.
    FromServer,
}
fn target_is_smb(target: &str, types: &BTreeMap<String, String>) -> bool {
    !target.starts_with('/')
        && target
            .split_once(':')
            .is_some_and(|(name, _)| remote_type(types, name).is_some_and(|s| s == "smb"))
}
fn name_direction(source_smb: bool, destination_smb: bool, destination_local: bool) -> Option<SmbNames> {
    match (source_smb, destination_smb) {
        (false, true) => Some(SmbNames::ToServer),
        (true, false) if destination_local => Some(SmbNames::FromServer),
        _ => None,
    }
}
pub fn request_name_direction(
    req: &TransferRequest,
    types: &BTreeMap<String, String>,
) -> Option<SmbNames> {
    if !raw_platform() {
        return None;
    }
    let smb = |e: &crate::models::Endpoint| {
        e.remote
            .as_ref()
            .and_then(|n| remote_type(types, n))
            .is_some_and(|k| k == "smb")
    };
    name_direction(
        smb(&req.source),
        smb(&req.destination),
        req.destination.remote.is_none(),
    )
}
/// rclone gained `--name-transform` in v1.70. An unreadable version is treated as current
/// so that the protection is not silently dropped.
pub fn name_transform_supported(version: Option<&str>) -> bool {
    let Some(text) = version else { return true };
    let Some(rest) = text.split('v').nth(1) else {
        return true;
    };
    let mut parts = rest.split(|c: char| !c.is_ascii_digit());
    match (
        parts.next().and_then(|s| s.parse::<u32>().ok()),
        parts.next().and_then(|s| s.parse::<u32>().ok()),
    ) {
        (Some(major), Some(minor)) => (major, minor) >= (1, 70),
        _ => true,
    }
}
pub fn name_transform_rules(direction: SmbNames) -> Vec<String> {
    let mut rules = Vec::with_capacity(10);
    for (plain, stored) in SMB_NAME_MAP {
        rules.push(match (direction, plain) {
            // ':' separates the two halves of a replace rule, so the colon needs a regex rule.
            (SmbNames::ToServer, ':') => format!("all,regex=:/{stored}"),
            (SmbNames::FromServer, ':') => format!("all,regex={stored}/:"),
            (SmbNames::ToServer, _) => format!("all,replace={plain}:{stored}"),
            (SmbNames::FromServer, _) => format!("all,replace={stored}:{plain}"),
        });
    }
    match direction {
        SmbNames::ToServer => {
            rules.push(format!("all,regex= $/{SMB_TRAILING_SPACE}"));
            rules.push(format!("all,regex=\\.$/{SMB_TRAILING_PERIOD}"));
        }
        SmbNames::FromServer => {
            rules.push(format!("all,regex={SMB_TRAILING_SPACE}$/ "));
            rules.push(format!("all,regex={SMB_TRAILING_PERIOD}$/."));
        }
    }
    rules
}
/// Adds the name rules to a copy, sync or move command whose endpoints call for them.
pub fn smb_name_arguments(
    args: Vec<String>,
    types: &BTreeMap<String, String>,
    version: Option<&str>,
) -> Vec<String> {
    smb_name_arguments_for(args, types, version, raw_platform())
}
fn smb_name_arguments_for(
    mut args: Vec<String>,
    types: &BTreeMap<String, String>,
    version: Option<&str>,
    raw: bool,
) -> Vec<String> {
    if !raw
        || !name_transform_supported(version)
        || !matches!(args.first().map(String::as_str), Some("copy" | "sync" | "move"))
    {
        return args;
    }
    let Some(boundary) = args.iter().position(|a| a == "--") else {
        return args;
    };
    let [source, destination] = &args[boundary + 1..] else {
        return args;
    };
    if args[..boundary]
        .iter()
        .any(|a| a.split('=').next() == Some(NAME_TRANSFORM))
    {
        return args;
    }
    let Some(direction) = name_direction(
        target_is_smb(source, types),
        target_is_smb(destination, types),
        destination.starts_with('/'),
    ) else {
        return args;
    };
    let flags = name_transform_rules(direction)
        .into_iter()
        .map(|rule| format!("{NAME_TRANSFORM}={rule}"));
    args.splice(boundary..boundary, flags);
    args
}
fn name_segment(segment: &str, direction: SmbNames) -> String {
    match direction {
        SmbNames::ToServer => {
            let mut out: String = segment
                .chars()
                .map(|c| {
                    SMB_NAME_MAP
                        .iter()
                        .find(|(plain, _)| *plain == c)
                        .map_or(c, |(_, stored)| *stored)
                })
                .collect();
            if out.ends_with(' ') {
                out.pop();
                out.push(SMB_TRAILING_SPACE);
            }
            if out.ends_with('.') {
                out.pop();
                out.push(SMB_TRAILING_PERIOD);
            }
            out
        }
        SmbNames::FromServer => {
            let mut out: String = segment
                .chars()
                .map(|c| {
                    SMB_NAME_MAP
                        .iter()
                        .find(|(_, stored)| *stored == c)
                        .map_or(c, |(plain, _)| *plain)
                })
                .collect();
            if out.ends_with(SMB_TRAILING_SPACE) {
                out.pop();
                out.push(' ');
            }
            if out.ends_with(SMB_TRAILING_PERIOD) {
                out.pop();
                out.push('.');
            }
            out
        }
    }
}
/// Spells a relative path the way the other side of the transfer stores it.
pub fn name_path(path: &str, direction: SmbNames) -> String {
    path.split('/')
        .map(|segment| name_segment(segment, direction))
        .collect::<Vec<_>>()
        .join("/")
}
/// One glob spelling that matches both sides of the transfer. Combining literal
/// characters in a class also preserves negated classes: two separate exclusion
/// rules would take their union and could exclude a file on only one side.
fn rule_spelling(rule: &str, direction: SmbNames) -> String {
    let Some((sign, pattern)) = rule.split_once(' ') else { return rule.to_owned() };
    if pattern.contains("{{") { return rule.to_owned() }
    let segments = pattern.split('/').map(|segment| {
        let mut out = String::new();
        let mut chars = segment.chars().peekable();
        let pairs = |trailing: bool| {
            let mut map = SMB_NAME_MAP.to_vec();
            if trailing { map.extend([(' ', SMB_TRAILING_SPACE), ('.', SMB_TRAILING_PERIOD)]); }
            if direction == SmbNames::FromServer {
                for pair in &mut map { *pair = (pair.1, pair.0); }
            }
            map
        };
        let class_char = |c: char| if c == '\\' { "\\\\".to_owned() } else { c.to_string() };
        while let Some(c) = chars.next() {
            if c == '[' {
                let mut lookahead = chars.clone();
                let mut class = Vec::new();
                let mut closed = false;
                for literal in lookahead.by_ref() {
                    if literal == ']' { closed = true; break; }
                    class.push(literal);
                }
                if closed && !class.is_empty() {
                    let contains = |c: char| class.contains(&c) || class.windows(3)
                        .any(|r| r[1] == '-' && r[0] <= c && c <= r[2]);
                    let additions: String = pairs(lookahead.peek().is_none()).iter()
                        .filter(|(from, to)| contains(*from) && !contains(*to))
                        .map(|(_, to)| class_char(*to)).collect();
                    if !additions.is_empty() {
                        let mut prefix = usize::from(matches!(class.first(), Some('!' | '^')));
                        if class.get(prefix) == Some(&'-') { prefix += 1; }
                        out.push('[');
                        out.extend(&class[..prefix]);
                        out.push_str(&additions);
                        out.extend(&class[prefix..]);
                        out.push(']');
                    } else {
                        out.push('[');
                        out.extend(&class);
                        out.push(']');
                    }
                    for _ in 0..=class.len() { chars.next(); }
                    continue;
                }
            }
            let escaped = c == '\\';
            let literal = if escaped {
                match chars.next() { Some(c) => c, None => { out.push(c); continue; } }
            } else { c };
            let mapping = pairs(chars.peek().is_none()).into_iter()
                .find(|(from, _)| *from == literal && (escaped || !matches!(literal, '?' | '*')));
            if let Some((from, to)) = mapping {
                out.push('[');
                out.push_str(&class_char(from));
                out.push_str(&class_char(to));
                out.push(']');
            } else {
                if escaped { out.push('\\'); }
                out.push(literal);
            }
        }
        out
    });
    format!("{sign} {}", segments.collect::<Vec<_>>().join("/"))
}
pub fn annotate_mounted_locations(locations: &mut [serde_json::Value], darwin: bool) {
    for item in locations {
        if item["group"] == "network" {
            item["connection"] = serde_json::json!(if darwin {
                "mac-mounted"
            } else {
                "system-mounted"
            });
        }
    }
}
#[cfg(test)]
mod smb_platform_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn windows_commands_retain_existing_encoding_behavior() {
        let original = ["copy", "--", "nas:path", "C:/target"]
            .map(str::to_owned)
            .to_vec();
        let types = BTreeMap::from([("nas".to_owned(), "smb".to_owned())]);
        assert_eq!(smb_arguments_for(original.clone(), &types, false), original);
    }
    #[test]
    fn only_os_mounted_network_locations_receive_mount_label() {
        let original = vec![
            json!({"name":"NAS","group":"network"}),
            json!({"name":"Disk","group":"local"}),
        ];
        let mut mac = original.clone();
        let mut linux = original;
        annotate_mounted_locations(&mut mac, true);
        annotate_mounted_locations(&mut linux, false);
        assert_eq!(mac[0]["connection"], "mac-mounted");
        assert!(mac[1].get("connection").is_none());
        assert_eq!(linux[0]["connection"], "system-mounted");
    }
}
fn mixed_smb(req: &TransferRequest, types: &BTreeMap<String, String>) -> bool {
    let endpoints = [&req.source, &req.destination];
    endpoints.iter().any(|e| e.remote.is_none())
        && endpoints.iter().any(|e| {
            e.remote
                .as_ref()
                .and_then(|n| remote_type(types, n))
                .is_some_and(|k| k == "smb")
        })
}
pub fn listing_name_flags(req: &TransferRequest, types: &BTreeMap<String, String>) -> Vec<String> {
    if raw_platform()
        && ((req.source.remote.is_none() && req.destination.remote.is_none())
            || mixed_smb(req, types))
    {
        vec![LOCAL_ENCODING.into()]
    } else {
        vec![]
    }
}
pub fn smb_filter_rules(
    rules: Vec<String>,
    req: &TransferRequest,
    types: &BTreeMap<String, String>,
) -> Vec<String> {
    // rclone filters both sides before transforming names. A single combined glob
    // keeps source and destination membership equal, including negated classes.
    let direction = request_name_direction(req, types);
    let normal_forms = cfg!(target_os = "macos") && mixed_smb(req, types);
    if direction.is_none() && !normal_forms {
        return rules;
    }
    let mut out: Vec<String> = vec![];
    for s in rules {
        let spellings = vec![direction.map_or_else(|| s.clone(), |direction| rule_spelling(&s, direction))];
        for spelling in spellings {
            let mut forms = vec![spelling.clone()];
            if normal_forms {
                forms.push(spelling.nfc().collect());
                forms.push(spelling.nfd().collect());
            }
            for form in forms {
                if !out.contains(&form) {
                    out.push(form);
                }
            }
        }
    }
    out
}
#[cfg(target_os = "macos")]
pub fn mounted_fs(path: &Path) -> Option<String> {
    use std::{
        ffi::CStr, fs::OpenOptions, io, mem::MaybeUninit, os::fd::AsRawFd,
        os::unix::fs::OpenOptionsExt,
    };
    let mut candidate = path;
    loop {
        let result = (|| -> io::Result<String> {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_EVTONLY | libc::O_CLOEXEC)
                .open(candidate)?;
            let mut info = MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: the descriptor remains open; fstatfs initializes info on success.
            if unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let info = unsafe { info.assume_init() };
            // SAFETY: statfs supplies a NUL-terminated mount type in f_fstypename.
            Ok(unsafe { CStr::from_ptr(info.f_fstypename.as_ptr()) }
                .to_string_lossy()
                .into_owned())
        })();
        match result {
            Ok(kind) => return Some(kind),
            Err(err) if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {
                candidate = candidate.parent()?
            }
            Err(_) => return None,
        }
    }
}
pub fn precision_message(request: &TransferRequest) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let (duration, systems) = detect_precision(request, mounted_fs)?;
        Some(format!(
            "偵測到 {}，時間容許差已自動設為 {duration}，避免因磁碟時間精度差異而重傳。",
            systems.join(", ")
        ))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = request;
        None
    }
}
pub fn automatic_modify_window(r: &TransferRequest) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        detect_precision(r, mounted_fs).map(|(duration, _)| duration)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = r;
        None
    }
}
pub fn detect_precision(
    r: &TransferRequest,
    mut lookup: impl FnMut(&Path) -> Option<String>,
) -> Option<(&'static str, Vec<String>)> {
    if r.options["modifyWindow"] != ""
        || (!matches!(
            r.options["comparison"].as_str(),
            Some("default" | "modtime")
        ) && r.options["updateOnly"] != true)
    {
        return None;
    }
    let mut kinds = BTreeMap::new();
    for endpoint in [&r.source, &r.destination]
        .into_iter()
        .filter(|e| e.remote.is_none())
    {
        let Some(kind) = lookup(Path::new(&endpoint.path)).map(|s| s.to_ascii_lowercase()) else {
            continue;
        };
        let precision = match kind.as_str() {
            "msdos" => (2000, "2s"),
            "hfs" => (1000, "1s"),
            "exfat" => (10, "10ms"),
            _ => continue,
        };
        kinds.insert(kind, precision);
    }
    let (_, duration) = kinds.values().copied().max()?;
    Some((duration, kinds.into_keys().collect()))
}
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
fn detect_modify_window(
    r: &TransferRequest,
    lookup: impl FnMut(&Path) -> Option<String>,
) -> Option<&'static str> {
    detect_precision(r, lookup).map(|(duration, _)| duration)
}
pub fn prune_empty_directories(
    source: &Path,
    destination: &Path,
    candidates: &[String],
    maximum: i64,
    dry_run: bool,
    cancelled: &AtomicBool,
    record: &mut dyn FnMut(&str, bool) -> Result<()>,
) -> Result<usize> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        pruning::prune(
            source,
            destination,
            candidates,
            maximum,
            dry_run,
            &mut || cancelled.load(std::sync::atomic::Ordering::Acquire),
            record,
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (
            source,
            destination,
            candidates,
            maximum,
            dry_run,
            cancelled,
            record,
        );
        Ok(0)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod pruning {
    use super::*;
    use std::{
        collections::HashSet,
        ffi::{CStr, CString},
        fs::{File, OpenOptions},
        io,
        mem::MaybeUninit,
        os::fd::{AsRawFd, FromRawFd, IntoRawFd},
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };

    fn cname(s: &str) -> Result<CString> {
        CString::new(s).map_err(|_| "空資料夾清理清單含有不安全的路徑。".into())
    }
    const FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    #[derive(PartialEq, Eq, Clone, Copy)]
    struct Identity {
        dev: u64,
        ino: u64,
    }
    impl Identity {
        fn on_volume_of(self, other: Self) -> bool {
            self.dev == other.dev
        }
    }
    #[cfg(test)]
    #[test]
    fn pruning_volume_boundaries_follow_device_not_inode_or_mount_id() {
        // Synthetic inode metadata only. Equal device IDs are accepted even for distinct mount IDs.
        let root = (Identity { dev: 9, ino: 21 }, 100);
        let same_volume_other_mount = (Identity { dev: 9, ino: 41 }, 200);
        let other_volume = (Identity { dev: 10, ino: 41 }, 300);
        assert_ne!(root.1, same_volume_other_mount.1);
        assert!(same_volume_other_mount.0.on_volume_of(root.0));
        assert!(!other_volume.0.on_volume_of(root.0));
    }
    fn identity(info: &std::fs::Metadata) -> Identity {
        Identity {
            dev: info.dev(),
            ino: info.ino(),
        }
    }
    fn lookup(parent: &File, name: &CStr) -> io::Result<(Identity, bool)> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: parent is open and name terminated. fstatat initializes st on success.
        if unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful fstatat initialized this stat.
        let st = unsafe { st.assume_init() };
        Ok((
            Identity {
                dev: st.st_dev as u64,
                ino: st.st_ino as u64,
            },
            st.st_mode & libc::S_IFMT == libc::S_IFDIR,
        ))
    }
    fn open_child(parent: &File, name: &CStr) -> io::Result<File> {
        // SAFETY: valid descriptor and terminated name; openat never follows a final symlink.
        let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), FLAGS) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: ownership of the freshly opened descriptor is moved to File.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
    struct Stream(*mut libc::DIR);
    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: this stream is uniquely owned.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    fn names(fd: &File) -> Result<Vec<String>> {
        // A new open file description has an independent directory cursor.
        let scan = open_child(fd, c".")
            .map_err(|_| "無法完整讀取來源目錄，已停止清理。")?
            .into_raw_fd();
        // SAFETY: fdopendir takes ownership on success; close on failure.
        let raw = unsafe { libc::fdopendir(scan) };
        if raw.is_null() {
            unsafe {
                libc::close(scan);
            }
            return Err("無法完整讀取來源目錄，已停止清理。".into());
        }
        let stream = Stream(raw);
        let mut out = vec![];
        loop {
            // SAFETY: platform errno is a pointer to this thread's errno.
            #[cfg(target_os = "macos")]
            unsafe {
                *libc::__error() = 0;
            }
            #[cfg(target_os = "linux")]
            unsafe {
                *libc::__errno_location() = 0;
            }
            // SAFETY: the stream is open and used exclusively on this thread.
            let entry = unsafe { libc::readdir(stream.0) };
            if entry.is_null() {
                let e = io::Error::last_os_error();
                return if e.raw_os_error() == Some(0) {
                    Ok(out)
                } else {
                    Err("來源目錄讀取不完整，已停止清理。".into())
                };
            }
            // SAFETY: a successful readdir returns a valid record with a terminated name until the next call.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }
                .to_str()
                .map_err(|_| "來源有無法辨識的檔名，已停止清理。")?;
            if !matches!(name, "." | "..") {
                out.push(name.to_owned());
            }
        }
    }
    struct Root<'a> {
        file: File,
        path: &'a Path,
        id: Identity,
    }
    impl<'a> Root<'a> {
        fn open(path: &'a Path) -> Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(FLAGS)
                .open(path)
                .map_err(|_| "同步位置無法讀取，已停止空資料夾清理。")?;
            let id = identity(
                &file
                    .metadata()
                    .map_err(|_| "目錄無法讀取，已停止空資料夾清理。")?,
            );
            let root = Self { file, path, id };
            root.validate()?;
            Ok(root)
        }
        fn validate(&self) -> Result<()> {
            let m = std::fs::symlink_metadata(self.path)
                .map_err(|_| "同步位置在清理期間改變，已停止清理。")?;
            if !m.is_dir() || identity(&m) != self.id {
                return Err("同步位置在清理期間改變，已停止清理。".into());
            }
            Ok(())
        }
        fn missing(&self, parts: &[&str]) -> Result<bool> {
            let mut chain = Chain::new(self);
            for (index, part) in parts.iter().enumerate() {
                let file = chain.last();
                let name = cname(part)?;
                let normalized: String = part.nfc().collect();
                if !names(file)?.iter().any(|s| s.nfc().eq(normalized.chars())) {
                    if lookup(file, &name).is_err_and(|e| e.raw_os_error() == Some(libc::ENOENT)) {
                        chain.validate()?;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                // A visible but unreadable name protects its entire subtree.
                if index + 1 == parts.len() || chain.push(name).is_err() {
                    return Ok(false);
                }
            }
            Ok(false)
        }
    }
    struct Chain<'a> {
        root: &'a Root<'a>,
        nodes: Vec<(CString, File, Identity)>,
    }
    impl<'a> Chain<'a> {
        fn new(root: &'a Root<'a>) -> Self {
            Self {
                root,
                nodes: vec![],
            }
        }
        fn last(&self) -> &File {
            self.nodes.last().map_or(&self.root.file, |n| &n.1)
        }
        fn push(&mut self, name: CString) -> Result<()> {
            let file =
                open_child(self.last(), &name).map_err(|_| "子目錄無法讀取，保留該目錄。")?;
            let id = identity(
                &file
                    .metadata()
                    .map_err(|_| "目錄無法讀取，已停止空資料夾清理。")?,
            );
            if !id.on_volume_of(self.root.id) {
                return Err("保留其他磁碟上的目錄。".into());
            }
            self.nodes.push((name, file, id));
            Ok(())
        }
        fn validate(&self) -> Result<()> {
            self.root.validate()?;
            let mut parent = &self.root.file;
            for (name, child, id) in &self.nodes {
                let (current, dir) =
                    lookup(parent, name).map_err(|_| "目錄路徑在清理期間改變，已停止清理。")?;
                if !dir || current != *id {
                    return Err("目錄路徑在清理期間改變，已停止清理。".into());
                }
                parent = child;
            }
            Ok(())
        }
    }
    pub(super) fn prune(
        source: &Path,
        destination: &Path,
        candidates: &[String],
        maximum: i64,
        dry_run: bool,
        cancelled: &mut dyn FnMut() -> bool,
        record: &mut dyn FnMut(&str, bool) -> Result<()>,
    ) -> Result<usize> {
        if maximum == 0 {
            return Ok(0);
        }
        if candidates.len() > 250000 {
            return Err("空資料夾清理清單過大，已停止清理。".into());
        }
        let mut unique = HashSet::new();
        let mut paths = Vec::new();
        for path in candidates {
            if !unique.insert(path.as_str()) {
                continue;
            }
            let parts: Vec<_> = path.split('/').collect();
            if parts.len() > 1024
                || parts
                    .iter()
                    .any(|s| matches!(*s, "" | "." | "..") || s.contains('\0'))
            {
                return Err("空資料夾清理清單含有不安全的路徑。".into());
            }
            paths.push((path, parts, path.nfc().collect::<String>()));
        }
        paths.sort_by(|(_, a, a_key), (_, b, b_key)| b.len().cmp(&a.len()).then(a_key.cmp(b_key)));
        let from = Root::open(source)?;
        let to = Root::open(destination)?;
        if from.id == to.id {
            return Err("來源與目的目錄不能相同。".into());
        }
        let mut count = 0usize;
        let mut planned = HashSet::new();
        for (path, parts, _) in paths {
            if cancelled() || (maximum >= 0 && count as i64 >= maximum) {
                break;
            }
            from.validate()?;
            to.validate()?;
            if !from.missing(&parts)? {
                continue;
            }
            let mut chain = Chain::new(&to);
            if parts
                .iter()
                .any(|part| cname(part).and_then(|n| chain.push(n)).is_err())
            {
                continue;
            }
            let entries = names(chain.last())?;
            if !(entries.is_empty()
                || dry_run
                    && entries
                        .iter()
                        .all(|s| planned.contains(&format!("{path}/{s}"))))
            {
                continue;
            }
            if cancelled() {
                break;
            }
            from.validate()?;
            chain.validate()?;
            if !from.missing(&parts)? {
                continue;
            }
            if !dry_run {
                // Revalidate the target after the complete second source listing.
                chain.validate()?;
                let Some((name, _directory, _)) = chain.nodes.pop() else {
                    return Err("不能刪除根目錄。".into());
                };
                if cancelled() {
                    break;
                }
                // SAFETY: only an empty directory may be removed, relative to the pinned parent.
                if unsafe {
                    libc::unlinkat(chain.last().as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR)
                } != 0
                {
                    let e = io::Error::last_os_error();
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENOENT | libc::ENOTEMPTY | libc::EEXIST | libc::ENOTDIR)
                    ) {
                        continue;
                    }
                    let code = e.raw_os_error().unwrap_or(libc::EIO);
                    // SAFETY: strerror returns a NUL-terminated OS error description.
                    let reason = unsafe { CStr::from_ptr(libc::strerror(code)) }.to_string_lossy();
                    return Err(format!("無法刪除空資料夾：{path}（{reason}）。"));
                }
            }
            count += 1;
            planned.insert(path.clone());
            record(path, dry_run)?;
        }
        Ok(count)
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn file_arrival_and_source_replacement_during_prune() {
        for replace_root in [false, true] {
            let root =
                std::env::temp_dir().join(format!("rbn-prune-race-{}", uuid::Uuid::new_v4()));
            let src = root.join("source");
            let dst = root.join("destination");
            fs::create_dir_all(&src).unwrap();
            fs::create_dir_all(dst.join("old")).unwrap();
            let mut checks = 0;
            let result = pruning::prune(
                &src,
                &dst,
                &["old".into()],
                -1,
                false,
                &mut || {
                    checks += 1;
                    if checks == 2 {
                        if replace_root {
                            fs::rename(&src, root.join("original")).unwrap();
                            fs::create_dir(&src).unwrap();
                        } else {
                            fs::write(dst.join("old/arrived"), b"preserve").unwrap();
                        }
                    }
                    false
                },
                &mut |_, _| panic!("entry was unexpectedly removed"),
            );
            if replace_root {
                assert!(result.is_err());
            } else {
                assert_eq!(result, Ok(0));
                assert_eq!(fs::read(dst.join("old/arrived")).unwrap(), b"preserve");
            }
            assert!(dst.join("old").is_dir());
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn volume_time_precision_uses_only_relevant_local_endpoints() {
        let input = json!({"mode":"copy","source":{"path":"/source","remote":null},"destination":{"path":"/dest","remote":null},"options":{},"selection":[],"dryRun":false});
        let mut request = TransferRequest::parse(&input).unwrap();
        for (source, dest, expected) in [
            ("hfs", "exfat", Some("1s")),
            ("apfs", "msdos", Some("2s")),
            ("apfs", "exfat", Some("10ms")),
            ("apfs", "unrecognized", None),
        ] {
            let mut seen = Vec::new();
            assert_eq!(
                detect_modify_window(&request, |p| {
                    seen.push(p.to_owned());
                    Some(if p == Path::new("/source") {
                        source.into()
                    } else {
                        dest.into()
                    })
                }),
                expected
            );
            assert_eq!(seen, [Path::new("/source"), Path::new("/dest")]);
        }
        request.options["modifyWindow"] = json!("5s");
        assert_eq!(
            detect_modify_window(&request, |_| panic!("explicit option was overridden")),
            None
        );
        request.options["modifyWindow"] = json!("");
        request.options["comparison"] = json!("checksum-only");
        assert_eq!(
            detect_modify_window(&request, |_| panic!("unexpected volume query")),
            None
        );
        request.options["updateOnly"] = json!(true);
        request.destination.remote = Some("remote".into());
        assert_eq!(
            detect_modify_window(&request, |p| {
                assert_eq!(p, Path::new("/source"));
                Some("exfat".into())
            }),
            Some("10ms")
        );
    }
}

pub fn preview_arguments(
    request: &TransferRequest,
    types: &BTreeMap<String, String>,
    failed_retries: bool,
) -> Result<(Vec<String>, Vec<String>)> {
    let options = &request.options;
    let complex = !request.selection.is_empty()
        && options["include"].as_array().is_some_and(|v| !v.is_empty());
    let mut args = request.arguments(complex.then_some(Path::new("<精確選取清單>")))?;
    let boundary = args
        .iter()
        .position(|arg| arg == "--")
        .ok_or("傳輸指令缺少端點。")?;
    let mut inserted = Vec::new();
    if !complex {
        let rules = crate::models::selection_filter_rules(request);
        inserted.extend(
            smb_filter_rules(rules, request, types)
                .into_iter()
                .map(|rule| format!("--filter={rule}")),
        );
    }
    inserted.push("--combined=-".into());
    args.splice(boundary..boundary, inserted);
    if failed_retries {
        for arg in &mut args {
            if arg.starts_with("--retries=") {
                *arg = "--retries=1".into();
            }
        }
    }
    let mut warnings = Vec::new();
    if request.mode == "sync" {
        let limit = options["maxDelete"].as_i64().unwrap_or(-1);
        warnings.push(if limit<0 {"同步會刪除目標端多出的檔案（本次不限刪除數量）。".into()}else{format!("同步會刪除目標端多出的檔案（本次最多刪除 {limit} 個；達上限前已刪除的檔案不會復原）。")});
        if !request.selection.is_empty() {
            warnings.push(
                "只將勾選的來源資料夾同步至目標同名子資料夾，未勾選的目標資料夾不會更動。".into(),
            );
        }
    }
    if request.mode == "move" {
        warnings.push("移動會在檔案傳送成功後刪除來源檔案。".into());
    }
    if request.mode == "sync" && options["deleteExcluded"] == true {
        warnings.push(
            "已開啟「刪除目標中符合排除規則的檔案」：目標端符合排除規則的檔案也會被刪除。".into(),
        );
    }
    if request.mode == "sync" && options["deleteMode"] == "before" {
        warnings.push(
            "目標端多出的檔案會在傳輸開始前先刪除；若後續傳輸失敗，已刪除的檔案不會復原。".into(),
        );
    }
    if options["comparison"] == "none" {
        warnings.push("本次會重傳範圍內的所有檔案（即使目標已有相同檔案）。".into());
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(message) = precision_message(request) {
            warnings.push(message);
        }
        if request.source.remote.is_none() && request.destination.remote.is_none() {
            warnings.push("macOS 本機互傳改用一般串流複製，避免繼承來源檔案的鎖定屬性；暫存檔驗證與完成後改名仍照常執行。".into());
        }
    }
    if options["localHashPolicy"] == "none"
        && (request.source.remote.is_none() || request.destination.remote.is_none())
    {
        let message = match options["comparison"].as_str() {
            Some("default") => Some("本機比對僅檢查檔案大小與修改時間，不讀取檔案內容算雜湊。"),
            Some("modtime") => Some("本機比對僅檢查修改時間，不讀取檔案內容算雜湊。"),
            Some("size") => Some("本機比對僅檢查檔案大小，不讀取檔案內容算雜湊。"),
            _ => None,
        };
        if let Some(message) = message {
            warnings.push(message.into());
        }
    } else if options["ignoreChecksum"] == true {
        warnings.push("已略過傳完後的雜湊驗證（傳送前的比對仍依所選比對方式執行）。".into());
    }
    if request.dry_run {
        warnings.push("預演不會實際改動檔案，以下為模擬統計結果。".into());
    }
    if complex {
        warnings.push(if request.mode=="sync" {"只同步勾選資料夾內符合包含規則的檔案（開始前會先掃描兩端檔名；該範圍內目標多出的檔案也會一併刪除）。"}else{"只處理勾選範圍內且符合篩選規則的檔案（開始前會先掃描來源）。"}.into());
    }
    Ok((smb_arguments(args, types), warnings))
}

pub fn display_command(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
            {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod canonical_smb_tests {
    use super::*;
    #[test]
    fn canonical_remote_lookup_keeps_the_original_target_spelling() {
        let types = BTreeMap::from([("Né".to_owned(), "smb".to_owned())]);
        let original = vec![
            "copy".into(),
            "--".into(),
            "Ne\u{301}:folder".into(),
            "/synthetic/destination".into(),
        ];
        let result = smb_arguments_for(original.clone(), &types, true);
        assert!(result.iter().any(|arg| arg == SMB_ENCODING));
        assert_eq!(&result[result.len() - 2..], &original[original.len() - 2..]);
    }
}

#[cfg(test)]
mod smb_name_tests {
    use super::*;
    fn types() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("nas".to_owned(), "smb".to_owned()),
            ("cloud".to_owned(), "drive".to_owned()),
        ])
    }
    fn command(mode: &str, source: &str, destination: &str) -> Vec<String> {
        [mode, "--retries=3", "--", source, destination]
            .map(str::to_owned)
            .to_vec()
    }
    fn rules(args: &[String]) -> Vec<&str> {
        args.iter()
            .filter_map(|a| a.strip_prefix("--name-transform="))
            .collect()
    }
    #[test]
    fn uploads_to_direct_smb_store_the_macos_stand_ins() {
        let args = smb_name_arguments_for(
            command("sync", "/Users/x/photos", "nas:share/photos"),
            &types(),
            Some("rclone v1.76.0"),
            true,
        );
        assert_eq!(
            rules(&args),
            [
                "all,replace=\":\u{f020}",
                "all,replace=*:\u{f021}",
                "all,regex=:/\u{f022}",
                "all,replace=<:\u{f023}",
                "all,replace=>:\u{f024}",
                "all,replace=?:\u{f025}",
                "all,replace=\\:\u{f026}",
                "all,replace=|:\u{f027}",
                "all,regex= $/\u{f028}",
                "all,regex=\\.$/\u{f029}",
            ]
        );
        assert_eq!(&args[args.len() - 3..], ["--", "/Users/x/photos", "nas:share/photos"]);
        let cloud = smb_name_arguments_for(
            command("copy", "cloud:photos", "nas:share/photos"),
            &types(),
            None,
            true,
        );
        assert_eq!(rules(&cloud).len(), 10);
    }
    #[test]
    fn downloads_from_direct_smb_restore_the_original_characters() {
        let args = smb_name_arguments_for(
            command("move", "nas:share/photos", "/Users/x/photos"),
            &types(),
            Some("rclone v1.70.0"),
            true,
        );
        let found = rules(&args);
        assert_eq!(found.len(), 10);
        assert_eq!(found[5], "all,replace=\u{f025}:?");
        assert_eq!(found[2], "all,regex=\u{f022}/:");
        assert_eq!(found[8], "all,regex=\u{f028}$/ ");
        assert_eq!(found[9], "all,regex=\u{f029}$/.");
    }
    #[test]
    fn other_commands_endpoints_platforms_and_old_rclone_are_left_alone() {
        let t = types();
        for (args, version, raw) in [
            (command("sync", "/a", "/b"), Some("rclone v1.76.0"), true),
            (command("sync", "nas:a", "nas:b"), Some("rclone v1.76.0"), true),
            (command("sync", "nas:a", "cloud:b"), Some("rclone v1.76.0"), true),
            (command("sync", "/a", "cloud:b"), Some("rclone v1.76.0"), true),
            (command("lsjson", "/a", "nas:b"), Some("rclone v1.76.0"), true),
            (command("sync", "/a", "nas:b"), Some("rclone v1.69.3"), true),
            (command("sync", "/a", "nas:b"), Some("rclone v1.76.0"), false),
        ] {
            assert_eq!(smb_name_arguments_for(args.clone(), &t, version, raw), args);
        }
        let mut own = command("sync", "/a", "nas:b");
        own.insert(1, "--name-transform=all,nfc".into());
        assert_eq!(
            smb_name_arguments_for(own.clone(), &t, Some("rclone v1.76.0"), true),
            own
        );
    }
    #[test]
    fn version_check_reads_major_and_minor() {
        assert!(name_transform_supported(Some("rclone v1.70.0")));
        assert!(name_transform_supported(Some("rclone v1.76.0-beta.1")));
        assert!(name_transform_supported(Some("rclone v2.0.0")));
        assert!(!name_transform_supported(Some("rclone v1.69.3")));
        assert!(name_transform_supported(Some("")));
        assert!(name_transform_supported(None));
    }
    #[test]
    fn paths_and_rules_convert_per_segment_and_round_trip() {
        let plain = "dir./a?b /x:y*.txt.";
        let stored = name_path(plain, SmbNames::ToServer);
        assert_eq!(stored, "dir\u{f029}/a\u{f025}b\u{f028}/x\u{f022}y\u{f021}.txt\u{f029}");
        assert_eq!(name_path(&stored, SmbNames::FromServer), plain);
        assert_eq!(name_path("two..", SmbNames::ToServer), "two.\u{f029}");
        assert_eq!(name_path("a.b c", SmbNames::ToServer), "a.b c");
        // Selection rules are escaped by models::escape_filter before they reach here.
        let rule = "+ /q\\?[ ]x\\*/end[ ]/dot./**";
        let server = rule_spelling(rule, SmbNames::ToServer);
        assert_eq!(server, "+ /q[?\u{f025}][ ]x[*\u{f021}]/end[\u{f028} ]/dot[.\u{f029}]/**");
        assert_eq!(rule_spelling(&server, SmbNames::FromServer), server);
        assert_eq!(rule_spelling("- *.tmp", SmbNames::ToServer), "- *.tmp");
        assert_eq!(rule_spelling("- ._*", SmbNames::ToServer), "- ._*");
        assert_eq!(rule_spelling("- **", SmbNames::ToServer), "- **");
        assert_eq!(rule_spelling("- {{a:b}}", SmbNames::ToServer), "- {{a:b}}");
    }
}
