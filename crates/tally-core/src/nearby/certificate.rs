use ring::error::Unspecified;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};

const NAME: &[u8] = b"Tally";
const HOST: &[u8] = b"localhost";
const VALID_FROM: &[u8] = b"750101000000Z";
const VALID_UNTIL: &[u8] = b"40960101000000Z";
const SERIAL_BYTES: usize = 16;
const VERSION_3: &[u8] = &[2];

const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const ALTERNATIVE_NAME: &[u8] = &[0x55, 0x1D, 0x11];
const EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
const P256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
const ECDSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];

const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const OBJECT_ID: u8 = 0x06;
const UTF8_STRING: u8 = 0x0C;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;
const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const DNS_NAME: u8 = 0x82;
const VERSION: u8 = 0xA0;
const EXTENSIONS: u8 = 0xA3;

const NO_UNUSED_BITS: &[u8] = &[0];
const SHORT_LENGTH: usize = 0x80;

pub(super) struct SelfSigned {
    pub certificate: Vec<u8>,
    pub key: Vec<u8>,
}

pub(super) fn self_signed() -> Result<SelfSigned, Unspecified> {
    let random = SystemRandom::new();
    let algorithm = &ECDSA_P256_SHA256_ASN1_SIGNING;
    let key = EcdsaKeyPair::generate_pkcs8(algorithm, &random)?;
    let pair = EcdsaKeyPair::from_pkcs8(algorithm, key.as_ref(), &random)?;
    let mut serial = [0; SERIAL_BYTES];
    random.fill(&mut serial)?;
    serial[0] = serial[0] & 0x7F | 0x40;

    let signature_kind = der(SEQUENCE, &[&der(OBJECT_ID, &[ECDSA_SHA256])]);
    let name = der(
        SEQUENCE,
        &[&der(
            SET,
            &[&der(
                SEQUENCE,
                &[&der(OBJECT_ID, &[COMMON_NAME]), &der(UTF8_STRING, &[NAME])],
            )],
        )],
    );
    let validity = der(
        SEQUENCE,
        &[
            &der(UTC_TIME, &[VALID_FROM]),
            &der(GENERALIZED_TIME, &[VALID_UNTIL]),
        ],
    );
    let public_key = der(
        SEQUENCE,
        &[
            &der(
                SEQUENCE,
                &[&der(OBJECT_ID, &[EC_PUBLIC_KEY]), &der(OBJECT_ID, &[P256])],
            ),
            &der(BIT_STRING, &[NO_UNUSED_BITS, pair.public_key().as_ref()]),
        ],
    );
    let hosts = der(SEQUENCE, &[&der(DNS_NAME, &[HOST])]);
    let extensions = der(
        SEQUENCE,
        &[&der(
            SEQUENCE,
            &[
                &der(OBJECT_ID, &[ALTERNATIVE_NAME]),
                &der(OCTET_STRING, &[&hosts]),
            ],
        )],
    );
    let contents = der(
        SEQUENCE,
        &[
            &der(VERSION, &[&der(INTEGER, &[VERSION_3])]),
            &der(INTEGER, &[&serial]),
            &signature_kind,
            &name,
            &validity,
            &name,
            &public_key,
            &der(EXTENSIONS, &[&extensions]),
        ],
    );
    let signature = pair.sign(&random, &contents)?;
    Ok(SelfSigned {
        certificate: der(
            SEQUENCE,
            &[
                &contents,
                &signature_kind,
                &der(BIT_STRING, &[NO_UNUSED_BITS, signature.as_ref()]),
            ],
        ),
        key: key.as_ref().to_vec(),
    })
}

fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let length: usize = parts.iter().map(|part| part.len()).sum();
    let mut out = vec![tag];
    if length < SHORT_LENGTH {
        out.push(length as u8);
    } else {
        let bytes = length.to_be_bytes();
        let used = &bytes[length.leading_zeros() as usize / 8..];
        out.push(SHORT_LENGTH as u8 | used.len() as u8);
        out.extend_from_slice(used);
    }
    out.extend(parts.iter().copied().flatten());
    out
}
