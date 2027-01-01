use std::ffi::c_void;

type Reference = *const c_void;
pub type Status = i32;

const UTF8: u32 = 0x0800_0100;
const UTF8_BYTES_PER_UNIT_MAX: isize = 3;

#[repr(C)]
struct Range {
    location: isize,
    length: isize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeArrayCallBacks: c_void;
    static kCFAbsoluteTimeIntervalSince1970: f64;
    fn CFDataCreate(allocator: Reference, bytes: *const u8, length: isize) -> Reference;
    fn CFArrayCreate(
        allocator: Reference,
        values: *const Reference,
        count: isize,
        callbacks: *const c_void,
    ) -> Reference;
    fn CFDateCreate(allocator: Reference, at: f64) -> Reference;
    fn CFStringCreateWithBytes(
        allocator: Reference,
        bytes: *const u8,
        length: isize,
        encoding: u32,
        external: u8,
    ) -> Reference;
    fn CFStringGetLength(string: Reference) -> isize;
    fn CFStringGetBytes(
        string: Reference,
        range: Range,
        encoding: u32,
        loss: u8,
        external: u8,
        buffer: *mut u8,
        capacity: isize,
        used: *mut isize,
    ) -> isize;
    fn CFErrorGetCode(error: Reference) -> isize;
    fn CFErrorCopyDescription(error: Reference) -> Reference;
    fn CFRelease(object: Reference);
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecCertificateCreateWithData(allocator: Reference, data: Reference) -> Reference;
    fn SecPolicyCreateSSL(server: u8, hostname: Reference) -> Reference;
    fn SecTrustCreateWithCertificates(
        certificates: Reference,
        policies: Reference,
        trust: *mut Reference,
    ) -> Status;
    fn SecTrustSetVerifyDate(trust: Reference, date: Reference) -> Status;
    fn SecTrustSetOCSPResponse(trust: Reference, response: Reference) -> Status;
    fn SecTrustSetAnchorCertificates(trust: Reference, anchors: Reference) -> Status;
    fn SecTrustSetAnchorCertificatesOnly(trust: Reference, only: u8) -> Status;
    fn SecTrustEvaluateWithError(trust: Reference, error: *mut Reference) -> bool;
}

struct Owned(Reference);

impl Owned {
    fn new(reference: Reference) -> Option<Self> {
        (!reference.is_null()).then_some(Self(reference))
    }

    fn require(reference: Reference, call: &'static str) -> Result<Self, TrustError> {
        Self::new(reference).ok_or(TrustError::Refused(call))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

#[derive(Debug)]
pub enum TrustError {
    BadCertificate,
    Refused(&'static str),
    Status(&'static str, Status),
    Rejected { code: isize, description: String },
}

fn data(bytes: &[u8]) -> Result<Owned, TrustError> {
    let len = isize::try_from(bytes.len()).expect("a slice is at most isize::MAX bytes");
    Owned::require(
        unsafe { CFDataCreate(std::ptr::null(), bytes.as_ptr(), len) },
        "CFDataCreate",
    )
}

fn array(items: &[Owned]) -> Result<Owned, TrustError> {
    let refs: Vec<Reference> = items.iter().map(|i| i.0).collect();
    let len = isize::try_from(refs.len()).expect("an array is at most isize::MAX items");
    Owned::require(
        unsafe {
            CFArrayCreate(
                std::ptr::null(),
                refs.as_ptr(),
                len,
                &raw const kCFTypeArrayCallBacks,
            )
        },
        "CFArrayCreate",
    )
}

fn certificate(der: &[u8]) -> Result<Owned, TrustError> {
    let data = data(der)?;
    Owned::new(unsafe { SecCertificateCreateWithData(std::ptr::null(), data.0) })
        .ok_or(TrustError::BadCertificate)
}

fn cert_array(ders: &[&[u8]]) -> Result<Owned, TrustError> {
    array(
        &ders
            .iter()
            .map(|d| certificate(d))
            .collect::<Result<Vec<_>, _>>()?,
    )
}

pub fn parses_certificate(der: &[u8]) -> bool {
    certificate(der).is_ok()
}

const fn checked(call: &'static str, status: Status) -> Result<(), TrustError> {
    if status != 0 {
        Err(TrustError::Status(call, status))
    } else {
        Ok(())
    }
}

fn text(string: &Owned) -> String {
    let length = unsafe { CFStringGetLength(string.0) };
    let cap = length * UTF8_BYTES_PER_UNIT_MAX;
    let (mut buf, mut used) = (vec![0_u8; usize::try_from(cap).unwrap_or(0)], 0);
    unsafe {
        CFStringGetBytes(
            string.0,
            Range {
                location: 0,
                length,
            },
            UTF8,
            0,
            0,
            buf.as_mut_ptr(),
            cap,
            &mut used,
        )
    };
    buf.truncate(usize::try_from(used).unwrap_or(0));
    String::from_utf8_lossy(&buf).into_owned()
}

pub struct ServerTrust<'a> {
    pub chain: &'a [&'a [u8]],
    pub host: &'a str,
    pub unix_seconds: u64,
    pub ocsp_response: Option<&'a [u8]>,
    pub anchors: &'a [&'a [u8]],
}

impl ServerTrust<'_> {
    pub fn evaluate(&self) -> Result<(), TrustError> {
        assert!(
            !self.chain.is_empty(),
            "a server presents at least one certificate"
        );
        let certs = cert_array(self.chain)?;
        let host_len =
            isize::try_from(self.host.len()).expect("a slice is at most isize::MAX bytes");
        let host = Owned::require(
            unsafe {
                CFStringCreateWithBytes(std::ptr::null(), self.host.as_ptr(), host_len, UTF8, 0)
            },
            "CFStringCreateWithBytes",
        )?;
        let policy = Owned::require(
            unsafe { SecPolicyCreateSSL(1, host.0) },
            "SecPolicyCreateSSL",
        )?;
        let mut trust = std::ptr::null();
        checked("SecTrustCreateWithCertificates", unsafe {
            SecTrustCreateWithCertificates(certs.0, policy.0, &mut trust)
        })?;
        let trust = Owned::require(trust, "SecTrustCreateWithCertificates")?;
        let date = Owned::require(
            unsafe {
                CFDateCreate(
                    std::ptr::null(),
                    self.unix_seconds as f64 - kCFAbsoluteTimeIntervalSince1970,
                )
            },
            "CFDateCreate",
        )?;
        checked("SecTrustSetVerifyDate", unsafe {
            SecTrustSetVerifyDate(trust.0, date.0)
        })?;
        if let Some(response) = self.ocsp_response {
            let responses = array(&[data(response)?])?;
            checked("SecTrustSetOCSPResponse", unsafe {
                SecTrustSetOCSPResponse(trust.0, responses.0)
            })?;
        }
        if !self.anchors.is_empty() {
            let anchors = cert_array(self.anchors)?;
            checked("SecTrustSetAnchorCertificates", unsafe {
                SecTrustSetAnchorCertificates(trust.0, anchors.0)
            })?;
            checked("SecTrustSetAnchorCertificatesOnly", unsafe {
                SecTrustSetAnchorCertificatesOnly(trust.0, 0)
            })?;
        }
        let mut error = std::ptr::null();
        if unsafe { SecTrustEvaluateWithError(trust.0, &mut error) } {
            return Ok(());
        }
        let error = Owned::require(error, "SecTrustEvaluateWithError")?;
        let code = unsafe { CFErrorGetCode(error.0) };
        let description = Owned::new(unsafe { CFErrorCopyDescription(error.0) })
            .map(|d| text(&d))
            .unwrap_or_default();
        Err(TrustError::Rejected { code, description })
    }
}
