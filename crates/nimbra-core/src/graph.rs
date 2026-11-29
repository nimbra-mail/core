//! Microsoft Graph, for one thing only: the signed-in user's own photo, shown on the
//! account (`my_photo`). Asked with a token for `User.Read` from the account's own sign-in
//! (`microsoft::Tokens::graph_token`), through the hardened GET (`fetching::get_signed_in`):
//! https, Graph's host only, a size cap, and the token sent to Graph alone.

use anyhow::Result;

use crate::fetching::{SignedIn, get_signed_in};
use crate::mail::{Offline, Photo};

const API: &str = "https://graph.microsoft.com/v1.0";
/// The largest photo downloaded.
const MAX_PHOTO: usize = 512 * 1024;

/// Where a Graph token comes from: the account's Microsoft sign-in.
pub trait Bearer {
    /// A token, `None` when the sign-in does not allow reading the profile.
    fn token(&self) -> Result<Option<String>>;
    /// Graph refused `token`: the next one asked for is new.
    fn refused(&self, token: &str);
}

impl Bearer for crate::microsoft::Tokens {
    fn token(&self) -> Result<Option<String>> {
        match self.graph_token() {
            Ok(token) => Ok(Some(token)),
            Err(error) if error.is::<crate::microsoft::NeedsConsent>() => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn refused(&self, token: &str) {
        self.forget_access(token);
    }
}

/// The signed-in user's own photo (`/me/photo/$value`), for the account: `NoPhoto` when
/// there is none or it is not a picture the apps show (`avatars::showable`), `NotAllowed`
/// when the sign-in may not read it (signing in again asks for it). A refused token is
/// renewed once. Errors when Graph could not be asked now. Blocking (network).
pub fn my_photo(access: &dyn Bearer) -> Result<Photo> {
    let url = format!("{API}/me/photo/$value");
    for _ in 0..2 {
        let Some(token) = access.token()? else {
            return Ok(Photo::NotAllowed);
        };
        let answer = get_signed_in(&url, "image/*", &token, MAX_PHOTO)
            .map_err(|_| anyhow::anyhow!(Offline).context("asking Microsoft for the photo"))?;
        match answer {
            SignedIn::Body(bytes) if crate::avatars::showable(&bytes).is_some() => {
                return Ok(Photo::Image(bytes));
            }
            SignedIn::Body(_) | SignedIn::Missing => return Ok(Photo::NoPhoto),
            SignedIn::Refused => access.refused(&token),
        }
    }
    Ok(Photo::NotAllowed)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::fetching::serve::{Reply, Server};

    /// Hands out the given tokens in turn, then none.
    struct Tokens {
        left: Mutex<Vec<&'static str>>,
        refused: Mutex<Vec<String>>,
    }

    impl Tokens {
        fn new(tokens: &[&'static str]) -> Self {
            Tokens {
                left: Mutex::new(tokens.iter().rev().copied().collect()),
                refused: Mutex::default(),
            }
        }
    }

    impl Bearer for Tokens {
        fn token(&self) -> Result<Option<String>> {
            Ok(self.left.lock().unwrap().pop().map(str::to_string))
        }

        fn refused(&self, token: &str) {
            self.refused.lock().unwrap().push(token.to_string());
        }
    }

    fn png(side: u32) -> Vec<u8> {
        let mut pixmap = resvg::tiny_skia::Pixmap::new(side, side).unwrap();
        pixmap.fill(resvg::tiny_skia::Color::from_rgba8(30, 30, 200, 255));
        pixmap.encode_png().unwrap()
    }

    const PHOTO: &str = "/v1.0/me/photo/$value";

    #[test]
    fn the_users_own_photo_comes_from_graph_and_a_refusal_is_not_allowed() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.reply(PHOTO, Reply::ok(png(96)));
        assert!(matches!(my_photo(&Tokens::new(&["a"])).unwrap(), Photo::Image(b) if b == png(96)));
        assert_eq!(server.signed_in(), [Some("Bearer a".into())]);
        server.reply(PHOTO, Reply::status(404));
        assert!(matches!(
            my_photo(&Tokens::new(&["a"])).unwrap(),
            Photo::NoPhoto
        ));
        server.reply(PHOTO, Reply::ok("<html>"));
        assert!(matches!(
            my_photo(&Tokens::new(&["a"])).unwrap(),
            Photo::NoPhoto
        ));
        // Too small to show, or over the cap: not a photo to keep.
        server.reply(PHOTO, Reply::ok(png(8)));
        assert!(matches!(
            my_photo(&Tokens::new(&["a"])).unwrap(),
            Photo::NoPhoto
        ));
        server.reply(PHOTO, Reply::ok(vec![0u8; MAX_PHOTO + 1]));
        assert!(matches!(
            my_photo(&Tokens::new(&["a"])).unwrap(),
            Photo::NoPhoto
        ));
        server.reply(PHOTO, Reply::status(503));
        assert!(my_photo(&Tokens::new(&["a"])).is_err());
        assert!(matches!(
            my_photo(&Tokens::new(&[])).unwrap(),
            Photo::NotAllowed
        ));
    }

    #[test]
    fn a_refused_token_is_renewed_once_then_not_allowed() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.reply(PHOTO, Reply::status(401));
        let tokens = Tokens::new(&["old", "new", "unused"]);
        assert!(matches!(my_photo(&tokens).unwrap(), Photo::NotAllowed));
        assert_eq!(*tokens.refused.lock().unwrap(), ["old", "new"]);
        assert_eq!(server.requests(), 2);
    }
}
