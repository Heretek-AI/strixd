//! Bounded `multipart/form-data` extraction for passthrough routes
//! (`/v1/audio/transcriptions`, `/v1/audio/translations`,
//! `/v1/images/edits`).
//!
//! The gateway never reserializes multipart bodies: it parses enough of
//! the original bytes to extract the `model` (and optional `stream`)
//! form fields, validates the envelope/boundaries, and forwards the
//! client's exact bytes, `Content-Type` and `Accept` upstream. Audio and
//! image payload bytes are never decoded as text and never logged.

use axum::http::{HeaderMap, header};

const MAX_BOUNDARY_LEN: usize = 70;
const MAX_PART_HEADERS_BYTES: usize = 64 * 1024;

/// Client-safe multipart parse failure. Messages never echo payload
/// bytes or parameter values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MultipartError {
    InvalidContentType,
    MissingBoundary,
    Malformed(&'static str),
    MissingModel,
    InvalidModel,
    DuplicateModel,
}

impl std::fmt::Display for MultipartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidContentType => {
                formatter.write_str("Content-Type must be multipart/form-data")
            }
            Self::MissingBoundary => {
                formatter.write_str("multipart/form-data requires a valid boundary parameter")
            }
            Self::Malformed(reason) => write!(formatter, "malformed multipart body: {reason}"),
            Self::MissingModel => {
                formatter.write_str("multipart field 'model' must be a non-empty string")
            }
            Self::InvalidModel => {
                formatter.write_str("multipart field 'model' must be valid UTF-8 text")
            }
            Self::DuplicateModel => {
                formatter.write_str("multipart field 'model' must appear at most once")
            }
        }
    }
}

/// Extracted metadata; the original request bytes remain untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MultipartMeta {
    pub model: String,
    pub stream: bool,
}

/// Extracts the boundary from the request's `Content-Type` header.
pub(crate) fn header_boundary(headers: &HeaderMap) -> Result<Vec<u8>, MultipartError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .ok_or(MultipartError::InvalidContentType)?
        .to_str()
        .map_err(|_| MultipartError::InvalidContentType)?;
    parse_content_type_boundary(content_type)
}

/// Parses `multipart/form-data; boundary=...` (quoted boundaries and
/// RFC 2045 quoted-pairs supported).
pub(crate) fn parse_content_type_boundary(content_type: &str) -> Result<Vec<u8>, MultipartError> {
    let bytes = content_type.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() && bytes[index] != b';' {
        index += 1;
    }
    let media_type = content_type[..index].trim();
    if !media_type.eq_ignore_ascii_case("multipart/form-data") {
        return Err(MultipartError::InvalidContentType);
    }
    if index >= bytes.len() {
        return Err(MultipartError::MissingBoundary);
    }
    let parameters = parse_parameters(&content_type[index..])?;
    let mut boundary: Option<Vec<u8>> = None;
    for (name, value) in parameters {
        if name != "boundary" {
            continue;
        }
        if boundary.is_some() {
            return Err(MultipartError::MissingBoundary);
        }
        if value.is_empty()
            || value.len() > MAX_BOUNDARY_LEN
            || value.bytes().any(|byte| !(0x20..=0x7e).contains(&byte))
        {
            return Err(MultipartError::MissingBoundary);
        }
        boundary = Some(value.into_bytes());
    }
    boundary.ok_or(MultipartError::MissingBoundary)
}

/// Parses a multipart body against the request headers and extracts the
/// required `model` field and optional `stream` field.
pub(crate) fn parse_multipart_meta(
    headers: &HeaderMap,
    raw: &[u8],
) -> Result<MultipartMeta, MultipartError> {
    let boundary = header_boundary(headers)?;
    parse_multipart_body(&boundary, raw)
}

/// Parses the multipart envelope, validating every part boundary and
/// closing delimiter. Only `model` and `stream` part bodies are read as
/// small UTF-8 form values; other parts (including binary files) are
/// skipped without decoding or copying.
pub(crate) fn parse_multipart_body(
    boundary: &[u8],
    raw: &[u8],
) -> Result<MultipartMeta, MultipartError> {
    let mut delimiter = Vec::with_capacity(boundary.len() + 2);
    delimiter.extend_from_slice(b"--");
    delimiter.extend_from_slice(boundary);
    if !raw.starts_with(&delimiter) {
        return Err(MultipartError::Malformed("missing opening boundary"));
    }
    let after_open = delimiter.len();
    if raw[after_open..].starts_with(b"--") {
        check_close_tail(&raw[after_open + 2..])?;
        return Err(MultipartError::MissingModel);
    }
    if !raw[after_open..].starts_with(b"\r\n") {
        return Err(MultipartError::Malformed(
            "boundary must be followed by CRLF",
        ));
    }
    let mut position = after_open + 2;
    let mut model: Option<String> = None;
    let mut stream = false;

    loop {
        let (part_headers, data_start) = parse_part_headers(raw, position)?;
        let disposition = part_headers
            .iter()
            .find(|(name, _)| name == "content-disposition")
            .map(|(_, value)| value.as_str())
            .ok_or(MultipartError::Malformed(
                "part missing Content-Disposition",
            ))?;
        let (disp_type, disp_params) = parse_disposition(disposition)?;
        if disp_type != "form-data" {
            return Err(MultipartError::Malformed(
                "Content-Disposition must be form-data",
            ));
        }
        let field_name = disp_params
            .iter()
            .find(|(name, _)| name == "name")
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.is_empty())
            .ok_or(MultipartError::Malformed(
                "form-data part requires a non-empty name",
            ))?;

        let marker = {
            let mut marker = Vec::with_capacity(boundary.len() + 4);
            marker.extend_from_slice(b"\r\n--");
            marker.extend_from_slice(boundary);
            marker
        };
        let mut search = data_start;
        let (part_end, next_position, closed) = loop {
            let Some(found) = find_subslice(raw, &marker, search) else {
                return Err(MultipartError::Malformed("missing closing boundary"));
            };
            let after = found + marker.len();
            if raw[after..].starts_with(b"\r\n") {
                break (found, after + 2, false);
            }
            if raw[after..].starts_with(b"--") {
                check_close_tail(&raw[after + 2..])?;
                break (found, raw.len(), true);
            }
            search = found + 1;
        };

        let value_bytes = &raw[data_start..part_end];
        match field_name {
            "model" => {
                if model.is_some() {
                    return Err(MultipartError::DuplicateModel);
                }
                let value =
                    std::str::from_utf8(value_bytes).map_err(|_| MultipartError::InvalidModel)?;
                if value.trim().is_empty() {
                    return Err(MultipartError::MissingModel);
                }
                model = Some(value.to_string());
            }
            "stream" => {
                let value = std::str::from_utf8(value_bytes)
                    .map_err(|_| MultipartError::Malformed("stream field must be UTF-8"))?;
                let normalized = value.trim().to_ascii_lowercase();
                if matches!(normalized.as_str(), "true" | "1") {
                    stream = true;
                } else if matches!(normalized.as_str(), "false" | "0" | "") {
                    stream = false;
                } else {
                    return Err(MultipartError::Malformed(
                        "stream field must be true or false",
                    ));
                }
            }
            _ => {}
        }

        if closed {
            break;
        }
        position = next_position;
    }

    let model = model.ok_or(MultipartError::MissingModel)?;
    Ok(MultipartMeta { model, stream })
}

fn check_close_tail(tail: &[u8]) -> Result<(), MultipartError> {
    if tail.is_empty() || tail == b"\r\n" {
        Ok(())
    } else {
        Err(MultipartError::Malformed(
            "unexpected data after closing boundary",
        ))
    }
}

fn parse_part_headers(
    raw: &[u8],
    start: usize,
) -> Result<(Vec<(String, String)>, usize), MultipartError> {
    let Some(header_end) = find_subslice(raw, b"\r\n\r\n", start) else {
        return Err(MultipartError::Malformed("part headers are not terminated"));
    };
    if header_end.saturating_sub(start) > MAX_PART_HEADERS_BYTES {
        return Err(MultipartError::Malformed("part headers exceed 64 KiB"));
    }
    let block = std::str::from_utf8(&raw[start..header_end])
        .map_err(|_| MultipartError::Malformed("part headers must be UTF-8"))?;
    let mut headers = Vec::new();
    for line in block.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            return Err(MultipartError::Malformed("part header missing ':'"));
        };
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty()
            || name
                .bytes()
                .any(|byte| !(0x21..=0x7e).contains(&byte) || matches!(byte, b':' | b' '))
        {
            return Err(MultipartError::Malformed("invalid part header name"));
        }
        let value = value.trim().to_string();
        if headers.iter().any(|(existing, _)| *existing == name) {
            return Err(MultipartError::Malformed("duplicate part header"));
        }
        headers.push((name, value));
    }
    Ok((headers, header_end + 4))
}

fn parse_disposition(value: &str) -> Result<(String, Vec<(String, String)>), MultipartError> {
    let bytes = value.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() && bytes[index] != b';' {
        index += 1;
    }
    let kind = value[..index].trim().to_ascii_lowercase();
    if kind.is_empty() {
        return Err(MultipartError::Malformed(
            "Content-Disposition type is missing",
        ));
    }
    let params = if index < bytes.len() {
        parse_parameters(&value[index..])?
    } else {
        Vec::new()
    };
    Ok((kind, params))
}

/// Parses `; name=value; name="quoted \"value\""` parameters. Parameter
/// names are ASCII case-insensitive; quoted values support backslash
/// escapes. CR/LF and control characters are rejected everywhere.
fn skip_ows(bytes: &[u8], index: &mut usize) {
    while *index < bytes.len() && matches!(bytes[*index], b' ' | b'\t') {
        *index += 1;
    }
}

fn parse_parameter_name(
    input: &str,
    bytes: &[u8],
    index: &mut usize,
) -> Result<String, MultipartError> {
    let name_start = *index;
    while *index < bytes.len() && !matches!(bytes[*index], b'=' | b';' | b' ' | b'\t') {
        let byte = bytes[*index];
        if !(0x21..=0x7e).contains(&byte) || byte == b'"' {
            return Err(MultipartError::Malformed("invalid parameter name"));
        }
        *index += 1;
    }
    if *index == name_start {
        return Err(MultipartError::Malformed("empty parameter name"));
    }
    let name = input[name_start..*index].to_ascii_lowercase();
    skip_ows(bytes, index);
    if *index >= bytes.len() || bytes[*index] != b'=' {
        return Err(MultipartError::Malformed("parameter missing '='"));
    }
    *index += 1;
    skip_ows(bytes, index);
    if *index >= bytes.len() {
        return Err(MultipartError::Malformed("parameter value missing"));
    }
    Ok(name)
}

fn parse_parameter_value(bytes: &[u8], index: &mut usize) -> Result<Vec<u8>, MultipartError> {
    if bytes[*index] == b'"' {
        let value = parse_quoted_parameter(bytes, index)?;
        skip_ows(bytes, index);
        if *index < bytes.len() && bytes[*index] != b';' {
            return Err(MultipartError::Malformed(
                "unexpected data after quoted parameter",
            ));
        }
        Ok(value)
    } else {
        parse_unquoted_parameter(bytes, index)
    }
}

/// Parses `; name=value; name="quoted \"value\""` parameters. Parameter
/// names are ASCII case-insensitive; quoted values support backslash
/// escapes. CR/LF and control characters are rejected everywhere.
fn parse_parameters(input: &str) -> Result<Vec<(String, String)>, MultipartError> {
    let bytes = input.as_bytes();
    let mut index = 0_usize;
    let mut out = Vec::new();
    while index < bytes.len() {
        while index < bytes.len() && matches!(bytes[index], b';' | b' ' | b'\t') {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let name = parse_parameter_name(input, bytes, &mut index)?;
        let value_bytes = parse_parameter_value(bytes, &mut index)?;
        let value = String::from_utf8(value_bytes)
            .map_err(|_| MultipartError::Malformed("parameter value must be UTF-8"))?;
        out.push((name, value));
        if index < bytes.len() {
            if bytes[index] != b';' {
                return Err(MultipartError::Malformed("unexpected data after parameter"));
            }
            index += 1;
        }
    }
    Ok(out)
}

fn parse_quoted_parameter(bytes: &[u8], index: &mut usize) -> Result<Vec<u8>, MultipartError> {
    *index += 1;
    let mut value = Vec::new();
    let mut closed = false;
    while *index < bytes.len() {
        let byte = bytes[*index];
        match byte {
            b'\\' => {
                if *index + 1 >= bytes.len() {
                    return Err(MultipartError::Malformed(
                        "unterminated quoted-pair in parameter",
                    ));
                }
                let escaped = bytes[*index + 1];
                if escaped == b'\r' || escaped == b'\n' || escaped < 0x20 {
                    return Err(MultipartError::Malformed(
                        "invalid quoted-pair in parameter",
                    ));
                }
                value.push(escaped);
                *index += 2;
            }
            b'"' => {
                *index += 1;
                closed = true;
                break;
            }
            b'\r' | b'\n' => {
                return Err(MultipartError::Malformed("newline inside quoted parameter"));
            }
            other if other < 0x20 && other != b'\t' || other == 0x7f => {
                return Err(MultipartError::Malformed(
                    "control character inside quoted parameter",
                ));
            }
            other => {
                value.push(other);
                *index += 1;
            }
        }
    }
    if closed {
        Ok(value)
    } else {
        Err(MultipartError::Malformed("unterminated quoted parameter"))
    }
}

fn parse_unquoted_parameter(bytes: &[u8], index: &mut usize) -> Result<Vec<u8>, MultipartError> {
    let start = *index;
    while *index < bytes.len() && !matches!(bytes[*index], b';' | b' ' | b'\t') {
        let byte = bytes[*index];
        if byte <= 0x20 || byte == 0x7f || byte == b'"' {
            return Err(MultipartError::Malformed("invalid unquoted parameter"));
        }
        *index += 1;
    }
    if *index == start {
        return Err(MultipartError::Malformed("invalid unquoted parameter"));
    }
    let value = bytes[start..*index].to_vec();
    while *index < bytes.len() && matches!(bytes[*index], b' ' | b'\t') {
        *index += 1;
    }
    if *index < bytes.len() && bytes[*index] != b';' {
        return Err(MultipartError::Malformed("invalid unquoted parameter"));
    }
    Ok(value)
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= haystack.len() || haystack.len() - from < needle.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(content_type: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(content_type).expect("valid header value"),
        );
        headers
    }

    #[test]
    fn content_type_boundary_supports_unquoted_quoted_and_escaped() {
        assert_eq!(
            parse_content_type_boundary("multipart/form-data; boundary=abc123").expect("unquoted"),
            b"abc123"
        );
        assert_eq!(
            parse_content_type_boundary("Multipart/Form-Data; charset=utf-8; BOUNDARY=\"a b;c\"")
                .expect("quoted"),
            b"a b;c"
        );
        assert_eq!(
            parse_content_type_boundary("multipart/form-data; boundary=\"a\\\"b\"")
                .expect("escaped"),
            b"a\"b"
        );
        assert_eq!(
            parse_content_type_boundary("multipart/form-data; boundary=abc;").expect("trailing ;"),
            b"abc"
        );
        assert_eq!(
            parse_content_type_boundary("multipart/form-data; boundary=b ; charset=utf-8")
                .expect("OWS before semicolon"),
            b"b"
        );
        assert_eq!(
            parse_content_type_boundary("multipart/form-data; boundary=b\t; charset=utf-8")
                .expect("OWT before semicolon"),
            b"b"
        );
    }

    #[test]
    fn content_type_boundary_rejects_missing_invalid_or_other_types() {
        for bad in [
            "application/json",
            "multipart/form-data",
            "multipart/form-data; boundary=",
            "multipart/form-data; boundary=\"\"",
            "multipart/form-data; boundary=\"unterminated",
            "multipart/form-data; boundary=a b",
            "multipart/form-data; boundary=a  b",
            "multipart/form-data; boundary=b c; charset=utf-8",
            "multipart/form-data; boundary=\"a\r\nb\"",
            "multipart/form-data; boundary=abc; boundary=def",
            &format!("multipart/form-data; boundary={}", "x".repeat(71)),
        ] {
            assert!(
                parse_content_type_boundary(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
        assert_eq!(
            parse_content_type_boundary("application/json"),
            Err(MultipartError::InvalidContentType)
        );
        assert_eq!(
            parse_content_type_boundary("multipart/form-data"),
            Err(MultipartError::MissingBoundary)
        );
    }

    #[test]
    fn multipart_parser_extracts_model_after_binary_file_and_validates_close() {
        let body = concat!(
            "------quoted boundary\r\n",
            "Content-Disposition: form-data; name=\"file\"; filename=\"clip.wav\"\r\n",
            "Content-Type: audio/wav\r\n\r\n",
            "RIFF\u{0}\u{1}\u{ff}\u{fe}\r\nstill-binary\r\n",
            "------quoted boundary\r\n",
            "Content-Disposition: form-data; name=\"model\"\r\n\r\n",
            "test-model\r\n",
            "------quoted boundary\r\n",
            "Content-Disposition: form-data; name=\"stream\"\r\n\r\n",
            "true\r\n",
            "------quoted boundary--\r\n"
        )
        .as_bytes()
        .to_vec();
        let meta = parse_multipart_meta(
            &headers("multipart/form-data; boundary=\"----quoted boundary\""),
            &body,
        )
        .expect("valid multipart");
        assert_eq!(
            meta,
            MultipartMeta {
                model: "test-model".to_string(),
                stream: true,
            }
        );
    }

    #[test]
    fn multipart_parser_rejects_missing_duplicate_and_malformed_parts() {
        let boundary = "b";
        let h = headers("multipart/form-data; boundary=b");
        let missing = b"--b\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\nx\r\n--b--\r\n";
        assert_eq!(
            parse_multipart_meta(&h, missing),
            Err(MultipartError::MissingModel)
        );
        let duplicate = b"--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\na\r\n--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nb\r\n--b--\r\n";
        assert_eq!(
            parse_multipart_meta(&h, duplicate),
            Err(MultipartError::DuplicateModel)
        );
        let empty_model =
            b"--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n  \r\n--b--\r\n";
        assert_eq!(
            parse_multipart_meta(&h, empty_model),
            Err(MultipartError::MissingModel)
        );
        let bad_close = b"--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nx";
        assert!(matches!(
            parse_multipart_meta(&h, bad_close),
            Err(MultipartError::Malformed(_))
        ));
        let trailing =
            b"--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nx\r\n--b--\r\nextra";
        assert!(matches!(
            parse_multipart_meta(&h, trailing),
            Err(MultipartError::Malformed(_))
        ));
        let bad_header = b"--b\r\nNot-A-Header\r\n\r\nx\r\n--b--\r\n";
        assert!(matches!(
            parse_multipart_meta(&h, bad_header),
            Err(MultipartError::Malformed(_))
        ));
        let non_utf8_model =
            b"--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n\xff\xfe\r\n--b--\r\n";
        assert_eq!(
            parse_multipart_meta(&h, non_utf8_model),
            Err(MultipartError::InvalidModel)
        );
        assert_eq!(boundary, "b");
    }

    #[test]
    fn boundary_like_bytes_not_followed_by_crlf_or_close_are_part_data() {
        let body = b"--b\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\n--bX\r\n--bnot\r\n--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ntest-model\r\n--b--\r\n";
        let meta = parse_multipart_body(b"b", body).expect("boundary-like bytes are data");
        assert_eq!(meta.model, "test-model");
    }
}
