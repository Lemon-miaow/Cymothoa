//! Links to stored media that open without the adapter's access token.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};

use hmac::{Hmac, Mac};
use sha2::Sha256;

pub(crate) const SIGNATURE_PARAM: &str = "sig";
const KEY_BYTES: usize = 32;
const SIGNATURE_BYTES: usize = 16;

/// Signs media links until the process ends.
#[derive(Clone, PartialEq, Eq)]
pub struct LinkKey([u8; KEY_BYTES]);

impl LinkKey {
    pub fn generate() -> io::Result<Self> {
        let mut key = [0u8; KEY_BYTES];
        File::open("/dev/urandom")?.read_exact(&mut key)?;
        Ok(Self(key))
    }
}

impl fmt::Debug for LinkKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LinkKey(..)")
    }
}

/// Builds and checks media links; a leaked link opens only the item it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaLinks {
    base: String,
    key: LinkKey,
}

impl MediaLinks {
    /// `base` is the scheme and authority of the endpoint that serves the links.
    pub fn new(base: String, key: LinkKey) -> Self {
        Self { base, key }
    }

    pub fn url(&self, native_msg_id: u64, element_id: &str) -> String {
        let path = format!("/media/{native_msg_id}/{}", path_segment(element_id));
        let tag = self.mac(&path).finalize().into_bytes();
        let signature = hex::encode(&tag[..SIGNATURE_BYTES]);
        format!("{}{path}?{SIGNATURE_PARAM}={signature}", self.base)
    }

    /// Checks the signature of a request path exactly as the client sent it.
    pub(crate) fn admits(&self, path: &str, signature: &str) -> bool {
        let mut tag = [0u8; SIGNATURE_BYTES];
        hex::decode_to_slice(signature, &mut tag).is_ok()
            && self.mac(path).verify_truncated_left(&tag).is_ok()
    }

    fn mac(&self, path: &str) -> Hmac<Sha256> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.key.0).expect("HMAC accepts any key size");
        mac.update(path.as_bytes());
        mac
    }
}

/// Ids of listed group files contain slashes, which would split the media route.
fn path_segment(id: &str) -> String {
    id.replace('%', "%25").replace('/', "%2F")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn test_links(base: &str) -> MediaLinks {
        MediaLinks::new(base.into(), LinkKey([7; KEY_BYTES]))
    }

    /// Splits a link into its part before the query and its signature.
    pub(crate) fn split_link(url: &str) -> (&str, &str) {
        url.split_once("?sig=").expect("signed link")
    }

    #[test]
    fn links_keep_slashes_of_listed_file_ids_inside_one_segment() {
        let links = test_links("http://h:1");
        assert_eq!(split_link(&links.url(7, "e1")).0, "http://h:1/media/7/e1");
        let listed = links.url(0, "/f-1%");
        assert_eq!(split_link(&listed).0, "http://h:1/media/0/%2Ff-1%25");
    }

    #[test]
    fn a_signature_opens_only_the_media_it_was_made_for() {
        let links = test_links("http://h:1");
        let url = links.url(7, "e1");
        let (_, signature) = split_link(&url);
        assert!(links.admits("/media/7/e1", signature));
        for path in ["/media/7/e2", "/media/8/e1", "/send_msg", "/media/7/e1/"] {
            assert!(!links.admits(path, signature), "{path}");
        }
        for forged in ["", "00", &signature[..30], &format!("{signature}00")] {
            assert!(!links.admits("/media/7/e1", forged), "{forged}");
        }
    }

    #[test]
    fn links_of_another_key_are_refused() {
        let base = || "http://h:1".to_owned();
        let mine = MediaLinks::new(base(), LinkKey::generate().expect("key"));
        let other = MediaLinks::new(base(), LinkKey::generate().expect("key"));
        let url = other.url(7, "e1");
        let (_, signature) = split_link(&url);
        assert!(other.admits("/media/7/e1", signature));
        assert!(!mine.admits("/media/7/e1", signature));
    }
}
