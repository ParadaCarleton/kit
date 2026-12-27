//! Resolve the Git remote for the repository selected by GitHub CLI.
use crate::process::{Outcome, fail, read};

/// Get the lowercase `owner/name` of a GitHub remote URL.
fn github_name(url: &str) -> Option<String> {
    let (authority, name) = if let Some((_, address)) = url.split_once("://") {
        address.split_once('/')?
    } else {
        url.split_once(':')?
    };
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let hostname = host.split_once(':').map_or(host, |(hostname, _)| hostname);
    hostname.eq_ignore_ascii_case("github.com").then(|| name.strip_suffix(".git").unwrap_or(name).to_lowercase())
}

/// Find the one Git remote that names the repository selected by `gh`.
pub fn github_remote(tool: &str) -> Outcome<String> {
    let repository = read(&["gh", "repo", "view", "--json", "nameWithOwner", "-q", ".nameWithOwner"])?.to_lowercase();
    let listing = read(&["jj", "git", "remote", "list"])?;
    let words: Vec<&str> = listing.split_whitespace().collect();
    let remotes: Vec<&str> = words.as_chunks().0.iter().filter(|[_, url]| github_name(url).as_deref() == Some(repository.as_str())).map(|[name, _]| *name).collect();
    match remotes[..] {
        [remote] => Ok(remote.to_owned()),
        _ => Err(fail(1, format!("{tool}: {} git remotes name github.com/{repository} ({}); {tool} needs exactly one", remotes.len(), remotes.join(" ")))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_github_remote_is_named_by_ssh_and_https_urls() {
        for url in ["git@github.com:Owner/Name.git", "https://github.com/owner/name", "ssh://git@GitHub.com:22/owner/name.git"] {
            assert_eq!(github_name(url).as_deref(), Some("owner/name"));
        }
        for url in ["ssh://box/home/name.git", "https://mirror-github.com/owner/name.git", "ssh://box/github.com/owner/name.git", "owner/name"] {
            assert_eq!(github_name(url), None);
        }
    }
}
