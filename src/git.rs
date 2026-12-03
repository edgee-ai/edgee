pub fn detect_origin() -> Option<String> {
    detect_raw_origin().map(|url| strip_userinfo(&url))
}

/// Drops `user:password@` from URL-shaped remotes so a token embedded in an
/// HTTPS remote is never sent as repo attribution. scp-style `git@host:o/r`
/// and anything unparsable pass through unchanged.
fn strip_userinfo(remote: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(remote) else {
        return remote.to_string();
    };
    if url.username().is_empty() && url.password().is_none() {
        return remote.to_string();
    }
    if url.set_username("").is_err() || url.set_password(None).is_err() {
        return remote.to_string();
    }
    url.to_string()
}

fn detect_raw_origin() -> Option<String> {
    get_remote_url("origin").or_else(|| {
        // fall back to the first configured remote
        let output = std::process::Command::new("git")
            .args(["remote"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let first = String::from_utf8(output.stdout)
            .ok()?
            .lines()
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)?;
        get_remote_url(&first)
    })
}

fn get_remote_url(remote: &str) -> Option<String> {
    std::process::Command::new("git")
        .args(["remote", "get-url", remote])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_tokens_and_passwords_are_dropped() {
        assert_eq!(
            strip_userinfo("https://ghp_secret@github.com/edgee-ai/edgee.git"),
            "https://github.com/edgee-ai/edgee.git"
        );
        assert_eq!(
            strip_userinfo("https://user:pass@gitlab.com/o/r.git"),
            "https://gitlab.com/o/r.git"
        );
    }

    #[test]
    fn ssh_urls_lose_their_user_too() {
        assert_eq!(
            strip_userinfo("ssh://git@github.com/o/r.git"),
            "ssh://github.com/o/r.git"
        );
    }

    #[test]
    fn clean_urls_scp_style_and_garbage_are_unchanged() {
        for remote in [
            "https://github.com/o/r.git",
            "git@github.com:edgee-ai/edgee.git",
            "not a url",
            "../relative/path",
        ] {
            assert_eq!(strip_userinfo(remote), remote);
        }
    }
}
