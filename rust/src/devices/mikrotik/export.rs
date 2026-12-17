use crate::read_contract::ReadError;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub(crate) struct Export {
    pub(crate) original: Zeroizing<String>,
    pub(crate) digest: [u8; 32],
}

pub(crate) async fn capture(
    session: &mut crate::ssh::Session,
    version: &str,
) -> Result<Export, ReadError> {
    stream(session, version, false).await
}
pub(crate) async fn interfaces(
    session: &mut crate::ssh::Session,
    version: &str,
) -> Result<Export, ReadError> {
    stream(session, version, true).await
}
async fn stream(
    session: &mut crate::ssh::Session,
    version: &str,
    interfaces: bool,
) -> Result<Export, ReadError> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| ReadError::Transport)?;
    let marker = format!("manager-end-{:032x}", u128::from_be_bytes(nonce));
    let raw = session.running_config(&marker, interfaces).await?;
    parse(Zeroizing::new(raw), &marker, version)
}

fn parse(mut raw: Zeroizing<String>, marker: &str, version: &str) -> Result<Export, ReadError> {
    let body = raw
        .strip_suffix('\n')
        .and_then(|s| s.trim_end_matches('\r').strip_suffix(marker))
        .filter(|s| s.ends_with('\n'))
        .ok_or(ReadError::InvalidResponse)?;
    let len = body.len();
    let mut lines = body.lines();
    let header = lines.next().ok_or(ReadError::InvalidResponse)?;
    if !header.starts_with("# ")
        || header.rsplit_once(" by RouterOS ").map(|p| p.1) != Some(version)
    {
        return Err(ReadError::InvalidResponse);
    }
    let mut hash = Sha256::new();
    let mut commands = 0;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if commands == 0
            && (line.starts_with("# software id = ")
                || line.starts_with("# model = ")
                || line.starts_with("# serial number = ")
                || line == "#"
                || line.starts_with("# system id = "))
        {
            continue;
        }
        if !line.starts_with('/') || line.chars().any(char::is_control) || line.ends_with('\\') {
            return Err(ReadError::InvalidResponse);
        }
        hash.update(line.as_bytes());
        hash.update(b"\n");
        commands += 1;
    }
    if commands == 0 {
        return Err(ReadError::InvalidResponse);
    }
    raw.truncate(len);
    Ok(Export {
        original: raw,
        digest: hash.finalize().into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_or_mixed_export_is_never_a_snapshot() {
        let check = |s: &str| parse(Zeroizing::new(s.to_owned()), "end", "7.20.8");
        let valid = "# 2026-01-01 by RouterOS 7.20.8\r\n# model = E60iUGS\r\n/interface vlan add vlan-id=12\r\nend\r\n";
        let Ok(first) = check(valid) else {
            unreachable!()
        };
        assert!(!first.original.contains("end"));
        assert_eq!(
            check(&valid.replace("01-01", "01-02"))
                .ok()
                .map(|v| v.digest),
            Some(first.digest)
        );
        for broken in [
            valid.replace("end", ""),
            valid.replace("end", "end\nmore"),
            valid.replace(
                "end",
                "#error exporting \"/system/routerboard/reset-button\"\nend",
            ),
            valid.replace("7.20.8", "7.21.5"),
            valid.replace("/interface vlan add vlan-id=12", ""),
            valid.replace("/interface", "failure:"),
        ] {
            assert!(check(&broken).is_err());
        }
    }
}
