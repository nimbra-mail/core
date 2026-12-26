//! Leaving a mailing list in one click (RFC 8058): the app asks the list itself, with a
//! POST, and no page is opened. Many of these addresses answer nothing else, so a browser,
//! which can only GET them, shows an error there.

use std::time::Duration;

use anyhow::{Context as _, Result};

use crate::http::{Error, Response};
use crate::mail::{Authenticity, NoAnswer, Offline};

/// The list answered, but not that it took the user off: its page may still do it, in the
/// browser.
#[derive(Debug)]
pub struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the list did not accept the request to unsubscribe")
    }
}

impl std::error::Error for Refused {}

/// Whether `leave` can be used on `link` (`mail::Message::unsubscribe`): it is https on a
/// host `leave` would ask, and the message's List-Unsubscribe-Post header (`post`) says the list takes it. Never for
/// mail whose sender is known to be forged.
pub(crate) fn one_click(link: Option<&str>, post: &str, authenticity: Authenticity) -> bool {
    link.is_some_and(|link| crate::rich::image_url(link).is_ok())
        && post
            .trim()
            .eq_ignore_ascii_case("List-Unsubscribe=One-Click")
        && authenticity != Authenticity::Fail
}

/// Asks the list at `link` to take the user off, when they press Unsubscribe on a message
/// that offers it (`mail::Message::one_click`). `Refused` when the list says no or has no
/// certificate to trust, `Offline` in the error when it could not be reached. Network.
///
/// The sender chose the address, so it is held to what a remote image is: https on a public
/// host. No cookie or sign-in goes with it, and no redirect is followed (RFC 8058 allows
/// none).
pub fn leave(link: &str) -> Result<()> {
    let url = crate::rich::image_url(link).map_err(|_| Refused)?;
    let agent = crate::http::build(
        crate::http::settings()
            .max_redirects(0)
            .https_only(true)
            .user_agent("Nimbra")
            .timeout_global(Some(Duration::from_secs(20)))
            .build(),
        Some(crate::rich::public_addresses),
    );
    let answer = agent
        .post(url.as_str())
        .send_form(&[("List-Unsubscribe", "One-Click")]);
    outcome(answer, url.host_str().unwrap_or_default())
}

/// What the `answer` of the list at `host` means.
fn outcome(answer: std::result::Result<Response, Error>, host: &str) -> Result<()> {
    match answer {
        Ok(answer) if (200..300).contains(&answer.status()) => Ok(()),
        Ok(_) | Err(Error::Status(..)) => Err(Refused.into()),
        // A host on a private network (`public_addresses`).
        Err(Error::Transport(ureq::Error::Io(io)))
            if io.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            Err(Refused.into())
        }
        // It was reached, but no secure connection could be made (its certificate has run
        // out): "offline" would be wrong, and would never offer its page.
        Err(Error::Transport(ureq::Error::Other(_))) => Err(Refused.into()),
        Err(Error::Transport(ureq::Error::Timeout(_))) => Err(Offline).context(NoAnswer {
            host: host.to_string(),
        }),
        Err(Error::Transport(_)) => Err(Offline.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetching::serve::{Reply, Server};

    #[test]
    fn a_list_is_left_with_a_post_to_its_whole_address() {
        let server = Server::start(&["list.example"]);
        server.reply("/u?id=a%2Bb&x=1", Reply::ok(""));
        leave("https://list.example/u?id=a%2Bb&x=1").unwrap();
        let log = server.log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].method, "POST");
        assert_eq!(log[0].body, b"List-Unsubscribe=One-Click");
        assert_eq!(
            log[0].header("content-type"),
            Some("application/x-www-form-urlencoded")
        );
    }

    #[test]
    fn an_error_or_a_redirect_is_not_taken_for_a_yes() {
        let server = Server::start(&["list.example"]);
        server.reply("/moved", Reply::redirect("https://list.example/page"));
        server.reply("/page", Reply::ok(""));
        for path in ["gone", "moved"] {
            let error = leave(&format!("https://list.example/{path}")).unwrap_err();
            assert!(error.is::<Refused>(), "{path}: {error:#}");
        }
        assert_eq!(server.asked(), ["list.example/gone", "list.example/moved"]);
    }

    #[test]
    fn a_list_that_cannot_be_reached_is_not_a_refusal() {
        let error = leave("https://nowhere.example/u").unwrap_err();
        assert!(error.is::<Offline>() && !error.is::<Refused>(), "{error:#}");
    }

    #[test]
    fn only_a_list_that_was_not_reached_is_offline() {
        let failed = |error| outcome(Err(Error::Transport(error)), "list.example").unwrap_err();
        let certificate = failed(ureq::Error::Other("certificate expired".into()));
        assert!(certificate.is::<Refused>(), "{certificate:#}");
        let private = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(failed(ureq::Error::Io(private)).is::<Refused>());
        assert!(failed(ureq::Error::HostNotFound).is::<Offline>());
        let slow = failed(ureq::Error::Timeout(ureq::Timeout::Global));
        assert!(slow.is::<Offline>() && slow.is::<NoAnswer>(), "{slow:#}");
    }

    #[test]
    fn addresses_on_this_machine_or_its_network_are_refused() {
        for link in [
            "http://example.com/u",
            "https://127.0.0.1/u",
            "https://localhost/u",
            "https://router.local/u",
            "mailto:leave@example.com",
        ] {
            assert!(leave(link).unwrap_err().is::<Refused>(), "{link}");
            let post = "List-Unsubscribe=One-Click";
            assert!(!one_click(Some(link), post, Authenticity::Pass), "{link}");
        }
    }

    #[test]
    fn one_click_needs_an_https_link_and_the_lists_word() {
        let link = Some("https://example.com/u");
        let post = "List-Unsubscribe=One-Click";
        assert!(one_click(link, post, Authenticity::Pass));
        assert!(one_click(
            link,
            " list-unsubscribe=one-click\r\n",
            Authenticity::Unknown
        ));
        assert!(!one_click(link, post, Authenticity::Fail));
        assert!(!one_click(link, "", Authenticity::Pass));
        assert!(!one_click(
            Some("mailto:u@example.com"),
            post,
            Authenticity::Pass
        ));
        assert!(!one_click(None, post, Authenticity::Pass));
    }
}
