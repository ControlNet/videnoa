/// Returns the value of cookie `name` from the raw bytes of one or more
/// `Cookie` request headers.
///
/// It parses header bytes directly so a non-ASCII foreign cookie on the same
/// host cannot make `HeaderValue::to_str()` reject the whole `Cookie` header.
/// A matching cookie whose value is not UTF-8 is skipped.
pub fn cookie_value<'a>(
    headers: impl IntoIterator<Item = &'a [u8]>,
    name: &str,
) -> Option<&'a str> {
    let prefix = name.as_bytes();
    headers.into_iter().find_map(|header| {
        header.split(|&b| b == b';').find_map(|part| {
            let value = part.trim_ascii().strip_prefix(prefix)?.strip_prefix(b"=")?;
            std::str::from_utf8(value).ok()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::cookie_value;

    const SESSION_COOKIE: &str = "videnoa_session";

    #[test]
    fn skips_non_ascii_foreign_cookies() {
        let utf8_foreign: &[u8] = b"theme=\xe6\x9a\x97\xe8\x89\xb2; videnoa_session=tok1";
        assert_eq!(cookie_value([utf8_foreign], SESSION_COOKIE), Some("tok1"));

        let raw_foreign: &[u8] = b"foreign=\x80\xff; videnoa_session=tok2; \xfe=val\x81";
        assert_eq!(cookie_value([raw_foreign], SESSION_COOKIE), Some("tok2"));
    }

    #[test]
    fn searches_every_header_and_ignores_prefix_collisions() {
        let headers: [&[u8]; 2] = [b"videnoa_session_extra=wrong", b"videnoa_session=tok3"];
        assert_eq!(cookie_value(headers, SESSION_COOKIE), Some("tok3"));
    }

    #[test]
    fn skips_a_non_utf8_value() {
        let non_utf8_session: &[u8] = b"videnoa_session=\xff\xfe";
        assert_eq!(cookie_value([non_utf8_session], SESSION_COOKIE), None);
    }
}
