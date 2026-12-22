//! Owner bearer token, stored as a 0600 file in the state directory.
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Read the token, creating a random one on first use.
pub fn load_or_create(path: &Path) -> Result<String> {
    if let Some(token) = existing(path)? {
        return Ok(token);
    }
    let mut raw = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    let token = crate::sha256_hex(&raw);
    // Write a private sibling and link it, so readers never see a partial token.
    // The random name never reuses a leftover, which may be the live token's inode.
    let name = crate::sha256_hex(token.as_bytes());
    let tmp = path.with_extension(format!("tmp-{}", &name[..16]));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(token.as_bytes())?;
    f.sync_all()?;
    let linked = std::fs::hard_link(&tmp, path);
    std::fs::remove_file(&tmp)?;
    match linked {
        Ok(()) => Ok(token),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            existing(path)?.ok_or_else(|| Error::from(ErrorKind::NotFound))
        }
        Err(e) => Err(e),
    }
}

fn existing(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(t) if t.trim().len() >= 32 => Ok(Some(t.trim().to_string())),
        Ok(_) => Err(Error::new(
            ErrorKind::InvalidData,
            "token file is too short",
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Check an `Authorization` header value without a content-dependent early exit.
pub fn authorized(header: Option<&str>, token: &str) -> bool {
    let Some(given) = header.and_then(|h| h.strip_prefix("Bearer ")) else {
        return false;
    };
    let (a, b) = (
        crate::sha256_hex(given.as_bytes()),
        crate::sha256_hex(token.as_bytes()),
    );
    a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn auth_token_is_stable_under_concurrent_first_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let tokens: Vec<_> = std::thread::scope(|s| {
            let load = || load_or_create(&path).unwrap();
            let threads: Vec<_> = (0..8).map(|_| s.spawn(load)).collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(tokens.iter().all(|t| *t == stored));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn auth_accepts_only_the_exact_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let token = load_or_create(&path).unwrap();
        assert_eq!(load_or_create(&path).unwrap(), token);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(authorized(Some(&format!("Bearer {token}")), &token));
        for bad in [
            "",
            "Bearer ",
            "Bearer x",
            token.as_str(),
            &format!("Basic {token}"),
            &format!("Bearer {token}x"),
            &format!("Bearer {}", &token[1..]),
        ] {
            assert!(!authorized(Some(bad), &token), "accepted {bad:?}");
        }
        assert!(!authorized(None, &token));
    }
}
