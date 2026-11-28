//! `encodeURIComponent` with JavaScript's exact unreserved set.

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

/// JavaScript leaves `A-Za-z0-9 - _ . ! ~ * ' ( )` unescaped.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// `encodeURIComponent(text)`. Rust strings never hold lone surrogates, so the
/// `URIError` path of the JavaScript original cannot occur.
pub fn encode_uri_component(text: &str) -> String {
    utf8_percent_encode(text, URI_COMPONENT).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_javascript_unreserved_set() {
        assert_eq!(encode_uri_component("Sheet1"), "Sheet1");
        assert_eq!(encode_uri_component("Bob''s Sheet"), "Bob''s%20Sheet");
        assert_eq!(
            encode_uri_component("Лист 1"),
            "%D0%9B%D0%B8%D1%81%D1%82%201"
        );
        assert_eq!(encode_uri_component("A-_.!~*'()"), "A-_.!~*'()");
        assert_eq!(encode_uri_component("a/b?c=d&e#f"), "a%2Fb%3Fc%3Dd%26e%23f");
        assert_eq!(encode_uri_component("USDILS=X"), "USDILS%3DX");
        assert_eq!(encode_uri_component("€"), "%E2%82%AC");
    }
}
