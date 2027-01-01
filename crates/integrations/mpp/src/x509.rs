use std::{fmt, net::IpAddr};

use graviola::{
    hashing::Sha256,
    key_agreement::p256::StaticPrivateKey,
    signing::ecdsa::{P256, SigningKey},
};
use nanocode_tempo::sha256;

fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    if content.len() < 0x80 {
        out.push(content.len() as u8);
    } else {
        let bytes = content.len().to_be_bytes();
        let skip = bytes.iter().take_while(|b| **b == 0).count();
        out.push(0x80 | (bytes.len() - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
    out.extend_from_slice(content);
    out
}

fn seq(parts: &[&[u8]]) -> Vec<u8> {
    der(0x30, &parts.concat())
}

fn oid(arcs: &[u64]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut push = |mut v: u64| {
        let mut d = vec![(v & 0x7f) as u8];
        while {
            v >>= 7;
            v > 0
        } {
            d.push((v & 0x7f) as u8 | 0x80);
        }
        out.extend(d.into_iter().rev());
    };
    let rest = match arcs {
        [a, b, rest @ ..] => {
            push(a * 40 + b);
            rest
        }
        rest => rest,
    };
    for &arc in rest {
        push(arc);
    }
    der(0x06, &out)
}

fn int(bytes: &[u8]) -> Vec<u8> {
    let bytes = &bytes[bytes.iter().take_while(|b| **b == 0).count()..];
    let mut out = Vec::with_capacity(bytes.len() + 1);
    if bytes.first().is_none_or(|b| *b >= 0x80) {
        out.push(0);
    }
    out.extend_from_slice(bytes);
    der(0x02, &out)
}

fn bits(unused: u8, bytes: &[u8]) -> Vec<u8> {
    der(0x03, &[&[unused], bytes].concat())
}

fn cn(name: &str) -> Vec<u8> {
    seq(&[&der(
        0x31,
        &seq(&[&oid(&[2, 5, 4, 3]), &der(0x0c, name.as_bytes())]),
    )])
}

fn ext(id: &[u64], critical: bool, value: &[u8]) -> Vec<u8> {
    let (id, val) = (oid(id), der(0x04, value));
    if critical {
        seq(&[&id, &der(0x01, &[0xff]), &val])
    } else {
        seq(&[&id, &val])
    }
}

#[derive(Debug)]
pub(crate) struct CertificateFault(String);

impl fmt::Display for CertificateFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<graviola::Error> for CertificateFault {
    fn from(e: graviola::Error) -> Self {
        Self(e.to_string())
    }
}

pub(crate) struct KeyPair {
    key: SigningKey<P256>,
    pkcs8: Vec<u8>,
    public_key: [u8; 65],
}

impl KeyPair {
    pub(crate) fn generate() -> Result<Self, CertificateFault> {
        let key = SigningKey::<P256> {
            private_key: StaticPrivateKey::new_random()?,
        };
        let mut buf = [0; 138];
        let pkcs8 = key.to_pkcs8_der(&mut buf)?.to_vec();
        Ok(Self {
            public_key: key.private_key.public_key_uncompressed(),
            key,
            pkcs8,
        })
    }

    pub(crate) fn pkcs8(&self) -> &[u8] {
        &self.pkcs8
    }

    fn spki(&self) -> Vec<u8> {
        let alg = seq(&[
            &oid(&[1, 2, 840, 10045, 2, 1]),
            &oid(&[1, 2, 840, 10045, 3, 1, 7]),
        ]);
        seq(&[&alg, &bits(0, &self.public_key)])
    }

    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, CertificateFault> {
        let mut buf = [0; 64];
        let (r, s) = self.key.sign::<Sha256>(&[msg], &mut buf)?.split_at(32);
        Ok(seq(&[&int(r), &int(s)]))
    }
}

fn sign_cert(
    sub: &KeyPair,
    sub_name: &[u8],
    iss: &KeyPair,
    iss_name: &[u8],
    exts: &[Vec<u8>],
) -> Result<Vec<u8>, CertificateFault> {
    let alg = seq(&[&oid(&[1, 2, 840, 10045, 4, 3, 2])]);
    let mut serial = sha256(sub.public_key)[..20].to_vec();
    serial[0] &= 0x7f;
    let validity = seq(&[&der(0x17, b"750101000000Z"), &der(0x18, b"40960101000000Z")]);
    let exts = seq(&exts.iter().map(Vec::as_slice).collect::<Vec<_>>());
    let tbs = seq(&[
        &der(0xa0, &int(&[2])),
        &int(&serial),
        &alg,
        iss_name,
        &validity,
        sub_name,
        &sub.spki(),
        &der(0xa3, &exts),
    ]);
    Ok(seq(&[&tbs, &alg, &bits(0, &iss.sign(&tbs)?)]))
}

pub(crate) struct Issuer {
    key: KeyPair,
    name: Vec<u8>,
}

impl Issuer {
    pub(crate) fn self_signed(key: KeyPair) -> Result<(Self, Vec<u8>), CertificateFault> {
        let name = cn("MPP forward proxy");
        let exts = [
            ext(&[2, 5, 29, 15], true, &bits(1, &[0b0000_0110])),
            ext(
                &[2, 5, 29, 14],
                false,
                &der(0x04, &sha256(key.spki())[..20]),
            ),
            ext(&[2, 5, 29, 19], true, &seq(&[&der(0x01, &[0xff])])),
        ];
        let cert = sign_cert(&key, &name, &key, &name, &exts)?;
        Ok((Self { key, name }, cert))
    }

    pub(crate) fn sign_server(
        &self,
        host: &str,
        key: &KeyPair,
    ) -> Result<Vec<u8>, CertificateFault> {
        let san = match host.parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => der(0x87, &ip.octets()),
            Ok(IpAddr::V6(ip)) => der(0x87, &ip.octets()),
            Err(_) if host.is_ascii() => der(0x82, host.as_bytes()),
            Err(_) => return Err(CertificateFault(format!("{host:?} is not an IA5 string"))),
        };
        let exts = [
            ext(
                &[2, 5, 29, 35],
                false,
                &seq(&[&der(0x80, &sha256(self.key.spki())[..20])]),
            ),
            ext(&[2, 5, 29, 17], false, &seq(&[&san])),
            ext(
                &[2, 5, 29, 37],
                false,
                &seq(&[&oid(&[1, 3, 6, 1, 5, 5, 7, 3, 1])]),
            ),
        ];
        sign_cert(
            key,
            &cn("rcgen self signed cert"),
            &self.key,
            &self.name,
            &exts,
        )
    }
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    let mut out = nanocode_tempo::base64::encode_url(bytes)
        .replace('-', "+")
        .replace('_', "/");
    out.extend(std::iter::repeat_n('=', (4 - out.len() % 4) % 4));
    out
}

pub(crate) fn pem(cert: &[u8]) -> String {
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in base64(cert).as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}
