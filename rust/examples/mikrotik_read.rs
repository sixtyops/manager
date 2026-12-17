//! Read the dedicated hEX S using a private access file and an approved SSH endpoint.

use std::{
    env,
    fs::File,
    io::{self, Read},
    net::IpAddr,
    os::unix::fs::MetadataExt,
    path::Path,
    process::ExitCode,
};

use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use rustix::{
    fs::{Mode, OFlags, open, openat},
    process::geteuid,
};
use sixtyops_manager::{
    bench,
    read_contract::{Credential, Fingerprint},
};
use zeroize::Zeroizing;

const LIMIT: u64 = 4096;

fn private_access(path: &Path) -> Option<Zeroizing<String>> {
    let parent = path.parent()?;
    if !path.is_absolute() || parent.canonicalize().ok()? != parent {
        return None;
    }
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let directory = File::from(open(parent, flags | OFlags::DIRECTORY, Mode::empty()).ok()?);
    let meta = directory.metadata().ok()?;
    if meta.uid() != geteuid().as_raw() || meta.mode() & 0o777 != 0o700 {
        return None;
    }
    let file = File::from(openat(&directory, path.file_name()?, flags, Mode::empty()).ok()?);
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o777 != 0o600
        || meta.nlink() != 1
    {
        return None;
    }
    let mut content = Zeroizing::new(String::new());
    file.take(LIMIT + 1).read_to_string(&mut content).ok()?;
    (content.len() as u64 <= LIMIT).then_some(content)
}

fn inputs<'a>(access: &'a str, approval: &str) -> Option<(IpAddr, Fingerprint, Credential<'a>)> {
    let mut fields = access.lines();
    let ip = fields
        .next()?
        .strip_prefix("IP: ")?
        .parse::<IpAddr>()
        .ok()?;
    let username = fields.next()?.strip_prefix("Username: ")?;
    let password = fields.next()?.strip_prefix("Password: ")?;
    if fields.next().is_some()
        || username.is_empty()
        || username.chars().any(char::is_whitespace)
        || password.trim().is_empty()
        || access.contains('\0')
        || username.eq_ignore_ascii_case("admin")
    {
        return None;
    }
    let (approved, key) = approval.trim_end().split_once(" SHA256:")?;
    if approved.parse::<IpAddr>().ok()? != ip {
        return None;
    }
    let pin = STANDARD_NO_PAD.decode(key).ok()?.try_into().ok()?;
    Some((ip, pin, Credential { username, password }))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("MikroTik bench failed ({reason})");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), &'static str> {
    let mut args = env::args_os().skip(1);
    let mode = args.next();
    let (live, both) = match mode.as_deref() {
        Some(arg) if arg == "--dry-run" => (false, false),
        Some(arg) if arg == "--read" => (true, false),
        Some(arg) if arg == "--dry-run-both" => (false, true),
        Some(arg) if arg == "--read-both" => (true, true),
        _ => return Err("specify --dry-run, --read, --dry-run-both or --read-both"),
    };
    if args.next().is_some() {
        return Err("unexpected arguments");
    }
    let path = env::var_os("SIXTYOPS_BENCH_MIKROTIK_ACCESS_FILE").ok_or("access file required")?;
    let access =
        private_access(Path::new(&path)).ok_or("check private file and directory permissions")?;
    let mut approval = String::new();
    io::stdin()
        .take(257)
        .read_to_string(&mut approval)
        .map_err(|_| "invalid approval")?;
    if approval.len() > 256 {
        return Err("invalid approval");
    }
    let (ip, pin, credential) =
        inputs(&access, &approval).ok_or("invalid access record or approval")?;
    let key_user = env::var("SIXTYOPS_BENCH_MIKROTIK_KEY_USER").unwrap_or_default();
    let key = if both {
        if key_user.is_empty()
            || key_user.chars().any(char::is_whitespace)
            || key_user.eq_ignore_ascii_case(credential.username)
            || key_user.eq_ignore_ascii_case("admin")
        {
            return Err("separate read-only key account required");
        }
        let path = env::var_os("SIXTYOPS_BENCH_MIKROTIK_KEY_FILE").ok_or("key file required")?;
        let pem = private_access(Path::new(&path)).ok_or("check key permissions")?;
        let private =
            russh::keys::PrivateKey::from_openssh(pem.as_bytes()).map_err(|_| "invalid key")?;
        if private.is_encrypted() || private.algorithm() != russh::keys::Algorithm::Ed25519 {
            return Err("dedicated Ed25519 key required");
        }
        Some((key_user.as_str(), private))
    } else {
        None
    };
    if !live {
        println!("MikroTik dry run passed. No device contact.");
        return Ok(());
    }
    match bench::verify_hex(ip, pin, &credential, key).await {
        Ok(version) if both => {
            println!("E60iUGS RouterOS {version} passed two password and two key reads.");
        }
        Ok(version) => println!("E60iUGS RouterOS {version} passed two pinned SSH reads."),
        Err(error) => {
            eprintln!("Reader returned {error}");
            return Err("two matching reads required");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn approval_binds_the_address_and_full_key() {
        let record = "IP: 192.0.2.1\nUsername: fixture\nPassword: value:with spaces \n";
        let approval = format!("192.0.2.1 SHA256:{}", STANDARD_NO_PAD.encode([7; 32]));
        assert!(
            inputs(record, &approval)
                .is_some_and(|(_, pin, c)| pin == [7; 32] && c.password == "value:with spaces ")
        );
        for invalid in [
            approval.replace("192.0.2.1", "192.0.2.2"),
            approval.replace("SHA256:", ""),
            format!("{approval}X"),
            "192.0.2.1 SHA256:AA".to_owned(),
        ] {
            assert!(inputs(record, &invalid).is_none());
        }
        for invalid in [
            record.replace("fixture", "admin"),
            record.replace("value:with spaces ", ""),
            format!("{record}IP: 192.0.2.1\n"),
        ] {
            assert!(inputs(&invalid, &approval).is_none());
        }
    }

    #[test]
    fn access_requires_private_directory_and_regular_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let file = root.join("access");
        fs::write(&file, "fixture")?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        assert!(private_access(&file).is_some());
        let alias = root.join("alias");
        symlink(&file, &alias)?;
        assert!(private_access(&alias).is_none());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        assert!(private_access(&file).is_none());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
        assert!(private_access(&file).is_none());
        Ok(())
    }
}
