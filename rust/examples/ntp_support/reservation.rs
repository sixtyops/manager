use std::{
    fs::File,
    io::{self, BufRead, BufReader},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path},
};

use rustix::fs::{CWD, Mode, OFlags, openat};
use zeroize::{Zeroize, Zeroizing};

use super::Input;

pub(super) fn check(input: &Input) -> io::Result<()> {
    let refusal =
        || io::Error::other("The protected owner reservation does not match the AP and run");
    let ip = input.address.ip().to_string();
    let reservation = format!("{ip} {} {}", input.serial, input.run_name);
    let expected = [
        (b"AP IP".as_slice(), ip.as_bytes()),
        (b"AP serial".as_slice(), input.serial.as_bytes()),
        (b"AP owner reservation".as_slice(), reservation.as_bytes()),
    ];
    let path = &input.access_file;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()?
        .parent()
        .ok_or_else(refusal)?
        .to_path_buf();
    if !path.is_absolute() || path.starts_with(root) {
        return Err(refusal());
    }
    let mut dir = openat(CWD, "/", OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
    let mut parts = path.components().skip(1).peekable();
    let file = loop {
        let Some(Component::Normal(part)) = parts.next() else {
            return Err(refusal());
        };
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        if parts.peek().is_none() {
            break File::from(openat(&dir, part, flags, Mode::empty())?);
        }
        dir = openat(&dir, part, flags | OFlags::DIRECTORY, Mode::empty())?;
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.permissions().mode() & 0o7777 != 0o600
    {
        return Err(refusal());
    }

    let mut matched = [false; 3];
    let mut source = BufReader::new(file);
    let mut line = Zeroizing::new(Vec::new());
    while source.read_until(b'\n', &mut line)? != 0 {
        if let Some((key, value)) = line
            .iter()
            .position(|byte| *byte == b':')
            .map(|index| (&line[..index], &line[index + 1..]))
            && let Some(index) = expected
                .iter()
                .position(|(name, _)| *name == key.trim_ascii())
        {
            if matched[index] || value.trim_ascii() != expected[index].1 {
                return Err(refusal());
            }
            matched[index] = true;
        }
        line.zeroize();
    }
    if matched.into_iter().all(|field| field) {
        Ok(())
    } else {
        Err(refusal())
    }
}
