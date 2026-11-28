//! The request head, read by `httparse` from a buffer the server bounds.

/// The most bytes a head may take, its closing blank line included.
pub(crate) const MAX_HEAD: usize = 16 * 1024;
/// The most header lines a head may carry after its request line.
const MAX_HEADERS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Version {
    Http10,
    Http11,
}

/// A complete head, borrowed from the bytes it was read from. Header values
/// come without surrounding whitespace.
#[derive(Debug)]
pub(crate) struct Head<'b> {
    pub(crate) version: Version,
    pub(crate) method: &'b str,
    pub(crate) target: &'b str,
    pub(crate) headers: Vec<(&'b str, &'b [u8])>,
    /// The bytes read after the head ended: the start of a body.
    pub(crate) rest: &'b [u8],
}

impl Head<'_> {
    /// Whether the client asks to close the connection after this request
    /// (RFC 9112, section 9.6).
    pub(crate) fn closes(&self) -> bool {
        self.headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
            .flat_map(|(_, value)| value.split(|&b| b == b','))
            .any(|option| option.trim_ascii().eq_ignore_ascii_case(b"close"))
    }
}

/// Why a head that ended could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unparsed {
    /// Not `HTTP/1.0` or `HTTP/1.1`, or `HTTP/1.0` with headers that do not
    /// parse.
    Version,
    /// Any other flaw, an obsolete line folding among them.
    Malformed,
}

/// What the bytes received so far make of the head.
#[derive(Debug)]
pub(crate) enum Scan<'b> {
    /// The head can still end in a later read.
    Partial,
    /// The head is over `MAX_HEAD` bytes or over `MAX_HEADERS` header lines.
    TooLarge,
    Done(Result<Head<'b>, Unparsed>),
}

/// Reads at most `MAX_HEAD` bytes of `buf`, so a caller that hands in more
/// still gets `TooLarge` for a head that does not end within the bound.
pub(crate) fn scan(bytes: &[u8]) -> Scan<'_> {
    let buf = &bytes[..bytes.len().min(MAX_HEAD)];
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(buf) {
        Ok(httparse::Status::Partial) if buf.len() == MAX_HEAD => Scan::TooLarge,
        Ok(httparse::Status::Partial) => Scan::Partial,
        Err(httparse::Error::TooManyHeaders) => Scan::TooLarge,
        Err(httparse::Error::Version) => Scan::Done(Err(Unparsed::Version)),
        // httparse reads the version before the headers, and the version
        // decides before any other flaw does.
        Err(_) if request.version == Some(0) => Scan::Done(Err(Unparsed::Version)),
        Err(_) => Scan::Done(Err(Unparsed::Malformed)),
        Ok(httparse::Status::Complete(end)) => {
            let version = match request.version {
                Some(0) => Version::Http10,
                Some(1) => Version::Http11,
                _ => return Scan::Done(Err(Unparsed::Version)),
            };
            let (Some(method), Some(target)) = (request.method, request.path) else {
                return Scan::Done(Err(Unparsed::Malformed));
            };
            let headers = request.headers.iter().map(|h| (h.name, h.value)).collect();
            Scan::Done(Ok(Head {
                version,
                method,
                target,
                headers,
                rest: &bytes[end..],
            }))
        }
    }
}
