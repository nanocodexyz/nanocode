use crate::egress::wire::Ca;
use graviola::{
    hashing::{Hash as _, Sha256, Sha384},
    key_agreement::p256::StaticPrivateKey,
    signing::{
        ecdsa::{P256, P384, SigningKey},
        eddsa::Ed25519SigningKey,
        rsa,
    },
};
use nanocode_sync::Atom;
use nanocode_x509::{self as x509, GeneralName, Moment, key_usage, oid};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject},
};
use std::{
    collections::HashMap,
    error::Error,
    fmt, io,
    net::IpAddr,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DnType {
    CountryName,
    LocalityName,
    StateOrProvinceName,
    OrganizationName,
    OrganizationalUnitName,
    CommonName,
    CustomDnType(Vec<u64>),
}

impl DnType {
    fn oid(&self) -> &[u64] {
        match self {
            Self::CountryName => oid::COUNTRY_NAME,
            Self::LocalityName => oid::LOCALITY_NAME,
            Self::StateOrProvinceName => oid::STATE_OR_PROVINCE_NAME,
            Self::OrganizationName => oid::ORGANIZATION_NAME,
            Self::OrganizationalUnitName => oid::ORGANIZATIONAL_UNIT_NAME,
            Self::CommonName => oid::COMMON_NAME,
            Self::CustomDnType(id) => id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExtendedKeyUsagePurpose {
    Any,
    ServerAuth,
    ClientAuth,
    CodeSigning,
    EmailProtection,
    TimeStamping,
    OcspSigning,
    Other(Vec<u64>),
}

impl ExtendedKeyUsagePurpose {
    fn oid(&self) -> &[u64] {
        match self {
            Self::Any => oid::ANY_EXTENDED_KEY_USAGE,
            Self::ServerAuth => oid::SERVER_AUTH,
            Self::ClientAuth => oid::CLIENT_AUTH,
            Self::CodeSigning => oid::CODE_SIGNING,
            Self::EmailProtection => oid::EMAIL_PROTECTION,
            Self::TimeStamping => oid::TIME_STAMPING,
            Self::OcspSigning => oid::OCSP_SIGNING,
            Self::Other(id) => id,
        }
    }
}

enum Signing {
    P256(SigningKey<P256>),
    P384(SigningKey<P384>),
    Ed25519(Ed25519SigningKey),
    Rsa(rsa::SigningKey),
}

pub struct KeyPair {
    signing: Signing,
    pkcs8: Vec<u8>,
    public_key: Vec<u8>,
    public_key_info: Vec<u8>,
    signature_algorithm: Vec<u8>,
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn ec_alg(curve: &[u64]) -> Vec<u8> {
    x509::algorithm(oid::EC_PUBLIC_KEY, Some(&x509::object_identifier(curve)))
}

impl KeyPair {
    pub fn generate() -> io::Result<Self> {
        let fail = |_| io::Error::other("generating a P-256 key failed");
        let key = SigningKey::<P256> {
            private_key: StaticPrivateKey::new_random().map_err(fail)?,
        };
        let mut doc = [0; 138];
        Self::from_pkcs8(key.to_pkcs8_der(&mut doc).map_err(fail)?)
    }

    pub fn from_pem(pem: &str) -> io::Result<Self> {
        match PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(io::Error::other)? {
            PrivateKeyDer::Pkcs8(key) => Self::from_pkcs8(key.secret_pkcs8_der()),
            _ => Err(invalid("the key is not a PKCS#8 private key")),
        }
    }

    pub fn from_pkcs8(pkcs8: &[u8]) -> io::Result<Self> {
        let (signing, public_key, key_alg, signature_algorithm) =
            if let Ok(key) = Ed25519SigningKey::from_pkcs8_der(pkcs8) {
                let alg = x509::algorithm(oid::ED25519, None);
                let pk = key.public_key().as_bytes().to_vec();
                (Signing::Ed25519(key), pk, alg.clone(), alg)
            } else if let Ok(key) = SigningKey::<P256>::from_pkcs8_der(pkcs8) {
                let pk = key.private_key.public_key_uncompressed().to_vec();
                (
                    Signing::P256(key),
                    pk,
                    ec_alg(oid::PRIME256V1),
                    x509::algorithm(oid::ECDSA_WITH_SHA256, None),
                )
            } else if let Ok(key) = SigningKey::<P384>::from_pkcs8_der(pkcs8) {
                let pk = key.private_key.public_key_uncompressed().to_vec();
                (
                    Signing::P384(key),
                    pk,
                    ec_alg(oid::SECP384R1),
                    x509::algorithm(oid::ECDSA_WITH_SHA384, None),
                )
            } else if let Ok(key) = rsa::SigningKey::from_pkcs8_der(pkcs8) {
                let mut enc = vec![0; pkcs8.len()];
                let pk = key
                    .public_key()
                    .to_pkcs1_der(&mut enc)
                    .map_err(|_| invalid("the RSA public key does not encode"))?
                    .to_vec();
                let null = x509::null();
                (
                    Signing::Rsa(key),
                    pk,
                    x509::algorithm(oid::RSA_ENCRYPTION, Some(&null)),
                    x509::algorithm(oid::SHA256_WITH_RSA_ENCRYPTION, Some(&null)),
                )
            } else {
                return Err(invalid(
                    "the key is not an Ed25519, ECDSA P-256, ECDSA P-384 or RSA key",
                ));
            };
        Ok(Self {
            signing,
            pkcs8: pkcs8.to_vec(),
            public_key_info: x509::subject_public_key_info(&key_alg, &public_key),
            public_key,
            signature_algorithm,
        })
    }

    pub fn serialize_der(&self) -> Vec<u8> {
        self.pkcs8.clone()
    }

    fn key_id(&self) -> Vec<u8> {
        Sha256::hash(&self.public_key_info).as_ref()[..20].to_vec()
    }

    fn sign(&self, msg: &[u8]) -> io::Result<Vec<u8>> {
        let fail = |_| io::Error::other("signing a certificate failed");
        let ecdsa = |fixed: &[u8]| {
            let (r, s) = fixed.split_at(fixed.len() / 2);
            x509::sequence(&[&x509::unsigned_integer(r), &x509::unsigned_integer(s)])
        };
        match &self.signing {
            Signing::P256(k) => {
                let mut buf = vec![0; self.public_key.len() - 1];
                k.sign::<Sha256>(&[msg], &mut buf).map_err(fail)?;
                Ok(ecdsa(&buf))
            }
            Signing::P384(k) => {
                let mut buf = vec![0; self.public_key.len() - 1];
                k.sign::<Sha384>(&[msg], &mut buf).map_err(fail)?;
                Ok(ecdsa(&buf))
            }
            Signing::Ed25519(k) => Ok(k.sign(msg).to_vec()),
            Signing::Rsa(k) => {
                let mut buf = vec![0; k.modulus_len_bytes()];
                k.sign_pkcs1_sha256(&mut buf, msg).map_err(fail)?;
                Ok(buf)
            }
        }
    }
}

pub struct Issuer {
    key: KeyPair,
    name: Vec<u8>,
    key_id: Vec<u8>,
}

fn dn(names: &[(DnType, &str)]) -> Vec<u8> {
    let attrs: Vec<(&[u64], &str)> = names.iter().map(|(k, v)| (k.oid(), *v)).collect();
    x509::name(&attrs)
}

impl Issuer {
    pub fn new(names: &[(DnType, &str)], key: KeyPair) -> Self {
        Self {
            key_id: key.key_id(),
            key,
            name: dn(names),
        }
    }

    pub fn from_certificate(der: &[u8], key: KeyPair) -> io::Result<Self> {
        let parsed = x509::parse_certificate(der)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if parsed.subject_public_key_info != key.public_key_info.as_slice() {
            return Err(invalid(
                "the key does not match the certificate's public key",
            ));
        }
        let key_id = parsed
            .subject_key_identifier
            .map_or_else(|| key.key_id(), <[u8]>::to_vec);
        Ok(Self {
            key,
            name: parsed.subject.to_vec(),
            key_id,
        })
    }

    fn sign_cert(
        &self,
        subject: &KeyPair,
        subject_name: &[u8],
        (not_before, not_after): (Moment, Moment),
        extensions: &[Vec<u8>],
    ) -> io::Result<Vec<u8>> {
        let mut serial = Sha256::hash(&subject.public_key).as_ref()[..20].to_vec();
        serial[0] &= 0x7f;
        let tbs = x509::Certificate {
            serial: &serial,
            signature_algorithm: &self.key.signature_algorithm,
            issuer: &self.name,
            not_before,
            not_after,
            subject: subject_name,
            subject_public_key_info: &subject.public_key_info,
            extensions,
        }
        .to_be_signed();
        Ok(x509::signed(
            &tbs,
            &self.key.signature_algorithm,
            &self.key.sign(&tbs)?,
        ))
    }
}

#[derive(Clone)]
pub struct Leaves {
    pub lifetime: Option<Lifetime>,
    pub cached: usize,
    pub usages: Vec<ExtendedKeyUsagePurpose>,
}

impl Default for Leaves {
    fn default() -> Self {
        Self {
            lifetime: None,
            cached: usize::MAX,
            usages: vec![ExtendedKeyUsagePurpose::ServerAuth],
        }
    }
}

#[derive(Clone, Copy)]
pub struct Lifetime {
    pub backdated: Duration,
    pub valid: Duration,
    pub renewed: Duration,
}

type Minted = HashMap<String, (Instant, Arc<ServerConfig>)>;

pub struct Tls {
    issuer: Issuer,
    ca_der: CertificateDer<'static>,
    ca_pem: String,
    upstream: Arc<ClientConfig>,
    leaves: Leaves,
    minted: Atom<Minted>,
}

#[derive(Debug)]
pub struct BadCa {
    what: &'static str,
    cause: Box<dyn Error + Send + Sync>,
}

impl fmt::Display for BadCa {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.what)
    }
}

impl Error for BadCa {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

fn bad(what: &'static str) -> impl FnOnce(io::Error) -> BadCa {
    move |cause| BadCa {
        what,
        cause: Box::new(cause),
    }
}

fn validity(lifetime: Option<Lifetime>) -> io::Result<(Moment, Moment)> {
    let Some(l) = lifetime else {
        return Ok((Moment::date(1975, 1, 1), Moment::date(4096, 1, 1)));
    };
    let secs = |t: SystemTime| {
        let e = t
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|_| invalid("a certificate's validity predates the Unix epoch"))?;
        i64::try_from(e.as_secs())
            .map_err(|_| invalid("a certificate's validity is past the representable range"))
    };
    let now = SystemTime::now();
    Ok((
        Moment::from_unix_seconds(secs(now - l.backdated)?),
        Moment::from_unix_seconds(secs(now + l.valid)?),
    ))
}

impl Tls {
    #[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
    pub fn new(name: &str) -> io::Result<Self> {
        let roots = rustls_platform_verifier::system_roots();
        if roots.is_empty() {
            return Err(io::Error::other("no trusted root certificates found"));
        }
        Self::with_roots(name, RootCertStore::clone(&roots))
    }

    #[cfg(not(all(unix, not(target_os = "android"), not(target_vendor = "apple"))))]
    pub fn new(name: &str) -> io::Result<Self> {
        let found = nanocode_platform::trust::load_native_certificates();
        let mut roots = RootCertStore::empty();
        if roots.add_parsable_certificates(found.certificates).0 == 0 {
            return Err(io::Error::other(format!(
                "no trusted root certificates found ({} errors loading them)",
                found.errors.len()
            )));
        }
        Self::with_roots(name, roots)
    }

    pub fn with_roots(name: &str, roots: RootCertStore) -> io::Result<Self> {
        nanocode_tls::cpu::check()?;
        let issuer = Issuer::new(&[(DnType::CommonName, name)], KeyPair::generate()?);
        let exts = [
            x509::key_usage(
                key_usage::KEY_CERT_SIGN | key_usage::CRL_SIGN | key_usage::DIGITAL_SIGNATURE,
            ),
            x509::subject_key_identifier(&issuer.key_id),
            x509::basic_constraints(Some(Some(0))),
        ];
        let der = issuer.sign_cert(&issuer.key, &issuer.name, validity(None)?, &exts)?;
        let pem = x509::pem("CERTIFICATE", &der, "\n");
        Self::issuing(
            issuer,
            CertificateDer::from(der),
            pem,
            roots,
            Leaves::default(),
        )
    }

    pub fn from_ca(ca: &Ca, roots: RootCertStore, leaves: Leaves) -> Result<Self, BadCa> {
        nanocode_tls::cpu::check().map_err(bad("this CPU"))?;
        let key = KeyPair::from_pem(&ca.key).map_err(bad("the egress CA's key"))?;
        let ca_der = CertificateDer::from_pem_slice(ca.cert.as_bytes())
            .map_err(|e| bad("the egress CA")(io::Error::other(e)))?;
        let issuer = Issuer::from_certificate(&ca_der, key).map_err(bad("the egress CA"))?;
        Self::issuing(issuer, ca_der, ca.cert.clone(), roots, leaves).map_err(bad("the egress CA"))
    }

    pub fn signed_by(
        issuer: Issuer,
        ca_pem: &str,
        roots: RootCertStore,
        leaves: Leaves,
    ) -> io::Result<Self> {
        nanocode_tls::cpu::check()?;
        let ca_der = CertificateDer::from_pem_slice(ca_pem.as_bytes()).map_err(io::Error::other)?;
        Self::issuing(issuer, ca_der, ca_pem.to_owned(), roots, leaves)
    }

    fn issuing(
        issuer: Issuer,
        ca_der: CertificateDer<'static>,
        ca_pem: String,
        roots: RootCertStore,
        leaves: Leaves,
    ) -> io::Result<Self> {
        let mut upstream = ClientConfig::builder_with_provider(Arc::new(nanocode_tls::provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        upstream.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            issuer,
            ca_der,
            ca_pem,
            upstream: Arc::new(upstream),
            leaves,
            minted: Atom::new(HashMap::new()),
        })
    }

    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    pub const fn ca_der(&self) -> &CertificateDer<'static> {
        &self.ca_der
    }

    pub fn upstream(&self) -> Arc<ClientConfig> {
        Arc::clone(&self.upstream)
    }

    fn cached(&self, minted: &Minted, host: &str) -> Option<Arc<ServerConfig>> {
        let (made, config) = minted.get(host)?;
        self.leaves
            .lifetime
            .is_none_or(|l| made.elapsed() < l.renewed)
            .then(|| Arc::clone(config))
    }

    pub fn server(&self, host: &str) -> io::Result<Arc<ServerConfig>> {
        if let Some(config) = self.minted.read(|m| self.cached(m, host)) {
            return Ok(config);
        }
        let alt = match IpAddr::from_str(host) {
            Ok(ip) => GeneralName::Ip(ip),
            Err(_) if host.is_ascii() => GeneralName::Dns(host),
            Err(_) => return Err(invalid("a certificate's DNS name is not ASCII")),
        };
        let mut exts = vec![
            x509::authority_key_identifier(&self.issuer.key_id),
            x509::subject_alt_name(&[alt], false),
        ];
        if !self.leaves.usages.is_empty() {
            let purposes: Vec<&[u64]> = self
                .leaves
                .usages
                .iter()
                .map(ExtendedKeyUsagePurpose::oid)
                .collect();
            exts.push(x509::extended_key_usage(&purposes));
        }
        let key = KeyPair::generate()?;
        let leaf = self.issuer.sign_cert(
            &key,
            &dn(&[(DnType::CommonName, host)]),
            validity(self.leaves.lifetime)?,
            &exts,
        )?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let mut config = ServerConfig::builder_with_provider(Arc::new(nanocode_tls::provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(leaf), self.ca_der.clone()], key)
            .map_err(io::Error::other)?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let (config, made) = (Arc::new(config), Instant::now());
        Ok(self.minted.update(|m| {
            if let Some(c) = self.cached(m, host) {
                return c;
            }
            if m.len() >= self.leaves.cached {
                m.clear();
            }
            m.insert(host.to_owned(), (made, Arc::clone(&config)));
            Arc::clone(&config)
        }))
    }
}
