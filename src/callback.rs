use std::fmt;

pub(crate) const MAX_CALLBACK_BYTES: usize = 64 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 128;

/// The untouched input for provider-specific parsing and signature checks.
#[derive(Clone, Copy)]
pub enum CallbackPayload<'a> {
    GetQuery(&'a str),
    PostForm(&'a str),
    PostJson(&'a [u8]),
}

/// HTTP headers preserve order, casing, byte values and duplicate fields.
/// Callers should apply their HTTP server's body and header limits.
#[derive(Clone, Copy)]
pub struct CallbackRequest<'a> {
    pub payload: CallbackPayload<'a>,
    pub headers: &'a [(&'a str, &'a [u8])],
}

impl<'a> CallbackRequest<'a> {
    pub const fn new(payload: CallbackPayload<'a>, headers: &'a [(&'a str, &'a [u8])]) -> Self {
        Self { payload, headers }
    }

    pub const fn get(query: &'a str) -> Self {
        Self::new(CallbackPayload::GetQuery(query), &[])
    }

    /// HTTP header names are ASCII case insensitive. Drivers decide how to handle duplicates.
    pub fn header_values(&self, name: &str) -> impl Iterator<Item = &'a [u8]> {
        self.headers
            .iter()
            .filter_map(move |&(key, value)| key.eq_ignore_ascii_case(name).then_some(value))
    }

    /// The callback accepts 64 KiB of payload and up to 128 headers with
    /// 16 KiB combined name and value bytes. Apply limits at the HTTP edge too.
    pub fn is_within_limits(&self) -> bool {
        let bytes = match self.payload {
            CallbackPayload::GetQuery(value) | CallbackPayload::PostForm(value) => value.len(),
            CallbackPayload::PostJson(value) => value.len(),
        };
        bytes <= MAX_CALLBACK_BYTES
            && self.headers.len() <= MAX_HEADERS
            && self
                .headers
                .iter()
                .try_fold(MAX_HEADER_BYTES, |remaining, (name, value)| {
                    remaining.checked_sub(name.len())?.checked_sub(value.len())
                })
                .is_some()
    }

    /// Decodes form fields in wire order, preserving duplicate keys.
    /// Returns `None` for JSON or when the callback exceeds the input limits.
    /// Drivers requiring strict parsing or raw signature checks can use the original payload.
    pub fn fields(&self) -> Option<url::form_urlencoded::Parse<'a>> {
        if !self.is_within_limits() {
            return None;
        }
        match self.payload {
            CallbackPayload::GetQuery(value) | CallbackPayload::PostForm(value) => {
                Some(url::form_urlencoded::parse(value.as_bytes()))
            }
            CallbackPayload::PostJson(_) => None,
        }
    }
}

impl fmt::Debug for CallbackRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CallbackRequest([redacted])")
    }
}
