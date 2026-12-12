//! Tests for crypto.rs.

use just_on_mac::crypto::{Sha256, Sha512, base64_decode, ed25519_verify, sha256_hex};

fn hex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2));
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha512_hex(data: &[u8]) -> String {
    let mut hash = Sha512::new();
    hash.update(data);
    to_hex(&hash.finish())
}

// Base64

#[test]
fn decodes_base64() {
    // RFC 4648 section 10
    for (text, bytes) in [
        ("", ""),
        ("Zg==", "f"),
        ("Zm8=", "fo"),
        ("Zm9v", "foo"),
        ("Zm9vYg==", "foob"),
        ("Zm9vYmE=", "fooba"),
        ("Zm9vYmFy", "foobar"),
    ] {
        assert_eq!(base64_decode(text).unwrap(), bytes.as_bytes(), "{text}");
    }
    let all: Vec<u8> = (0..=255).collect();
    let text = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+/w==";
    assert_eq!(base64_decode(text).unwrap(), all);
    assert_eq!(
        base64_decode("KrO6vVqAJozBSnfrLuyhBU/Kfhg8klI8ftl7CQ2sV98=").unwrap(),
        hex("2ab3babd5a80268cc14a77eb2eeca1054fca7e183c92523c7ed97b090dac57df")
    );
}

#[test]
fn refuses_base64_that_is_not_strict() {
    for text in [
        "Zg",
        "Zg=",
        "Zg===",
        "Z===",
        "Z",
        "Zm9",
        "Zm9v=",
        "Zm9v==",
        "====",
        "=",
        "==",
        "Zg=a",
        "Z=g=",
        "=Zg=",
        " Zg==",
        "Zg== ",
        "Zg==\n",
        "Zm9v\nYmFy",
        "Zm-v",
        "Zm_v",
        "Zm9v\0",
        "Zm9vé", // Unused bits that aren't zero
        "Zh==",
        "Zm9=",
        "Zm9vYh==",
        "Zm9vYmF=",
    ] {
        assert_eq!(base64_decode(text), None, "{text:?}");
    }
}

// SHA-256 and SHA-512

/// FIPS 180-4 examples, and lengths around the block boundaries, checked
/// with /usr/bin/shasum.
const CHECKSUMS: [(&str, usize, &str, &str); 13] = [
    (
        "",
        1,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e",
    ),
    (
        "abc",
        1,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
    ),
    (
        "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
        1,
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        "204a8fc6dda82f0a0ced7beb8e08a41657c16ef468b228a8279be331a703c33596fd15c13b1b07f9aa1d3bea57789ca031ad85c7a71dd70354ec631238ca3445",
    ),
    (
        "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu",
        1,
        "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
        "8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909",
    ),
    (
        "a",
        1_000_000,
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0",
        "e718483d0ce769644e2e42c7bc15b4638e1f98b13b2044285632a803afa973ebde0ff244877ea60a4cb0432ce577c31beb009c5c2c49aa2e4eadb217ad8cc09b",
    ),
    (
        "a",
        55,
        "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
        "b0220c772cbf6c1822e2cb38a437d0e1d58772417a4bbb21c961364f8b6143e05aa6316dca8d1d7b19e16448419076395f6086cb55101fbd6d5497b148e1745f",
    ),
    (
        "a",
        56,
        "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a",
        "962b64aae357d2a4fee3ded8b539bdc9d325081822b0bfc55583133aab44f18bafe11d72a7ae16c79ce2ba620ae2242d5144809161945f1367f41b3972e26e04",
    ),
    (
        "a",
        63,
        "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34",
        "c1b0f5c6d3b03dfe4a2602e67242f54e344090b66e01100a469b129f583f016c7e27dddeaa438393dcc7ec54b0b57c9ba7af007f9b56db5f6fb677d972a31362",
    ),
    (
        "a",
        64,
        "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb",
        "01d35c10c6c38c2dcf48f7eebb3235fb5ad74a65ec4cd016e2354c637a8fb49b695ef3c1d6f7ae4cd74d78cc9c9bcac9d4f23a73019998a7f73038a5c9b2dbde",
    ),
    (
        "a",
        111,
        "6374f73208854473827f6f6a3f43b1f53eaa3b82c21c1a6d69a2110b2a79baad",
        "fa9121c7b32b9e01733d034cfc78cbf67f926c7ed83e82200ef86818196921760b4beff48404df811b953828274461673c68d04e297b0eb7b2b4d60fc6b566a2",
    ),
    (
        "a",
        112,
        "f54353008a2553262ecdc4a34749563ba0950e8b0fc8652780b0a614b99683c1",
        "c01d080efd492776a1c43bd23dd99d0a2e626d481e16782e75d54c2503b5dc32bd05f0f1ba33e568b88fd2d970929b719ecbb152f58f130a407c8830604b70ca",
    ),
    (
        "a",
        127,
        "c57e9278af78fa3cab38667bef4ce29d783787a2f731d4e12200270f0c32320a",
        "828613968b501dc00a97e08c73b118aa8876c26b8aac93df128502ab360f91bab50a51e088769a5c1eff4782ace147dce3642554199876374291f5d921629502",
    ),
    (
        "a",
        128,
        "6836cf13bac400e9105071cd6af47084dfacad4e5e302c94bfed24e013afb73e",
        "b73d1929aa615934e61a871596b3f3b33359f42b8175602e89f7e06e5f658a243667807ed300314b95cacdd579f3e33abdfbe351909519a846d465c59582f321",
    ),
];

#[test]
fn calculates_sha256_and_sha512() {
    for (text, times, sha256, sha512) in CHECKSUMS {
        let data = text.repeat(times);
        assert_eq!(sha256_hex(data.as_bytes()), sha256, "{text} x {times}");
        assert_eq!(sha512_hex(data.as_bytes()), sha512, "{text} x {times}");
    }
}

#[test]
fn gets_the_same_checksum_in_pieces() {
    let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + i / 3) as u8).collect();
    let whole256 = sha256_hex(&data);
    let whole512 = sha512_hex(&data);
    for size in [1, 3, 55, 63, 64, 65, 111, 127, 128, 129, 500] {
        let mut sha256 = Sha256::new();
        let mut sha512 = Sha512::new();
        for piece in data.chunks(size) {
            sha256.update(piece);
            sha256.update(&[]);
            sha512.update(piece);
        }
        assert_eq!(to_hex(&sha256.finish()), whole256, "{size}");
        assert_eq!(to_hex(&sha512.finish()), whole512, "{size}");
    }
}

// Ed25519

/// RFC 8032 section 7.1: public key, message, signature.
const RFC_8032: [(&str, &str, &str); 4] = [
    (
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        "",
        "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
    ),
    (
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        "72",
        "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
    ),
    (
        "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
        "af82",
        "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
    ),
    (
        "ec172b93ad5e563bf4932c70e1245034c35467ef2efd4d64ebf819683467e2bf",
        "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
        "dc2a4459e7369633a52b1bf277839a00201009a3efbf3ecb69bea2186c26b58909351fc9ac90b3ecfdfbc7c66431e0303dca179c138ac17ad9bef1177331a704",
    ),
];

#[test]
fn accepts_rfc_8032_signatures() {
    for (key, message, signature) in RFC_8032 {
        assert!(
            ed25519_verify(&hex(key), &hex(message), &hex(signature)),
            "{key}"
        );
    }
}

#[test]
fn refuses_changed_signatures_keys_and_messages() {
    for (key, message, signature) in RFC_8032 {
        let (key, message, signature) = (hex(key), hex(message), hex(signature));
        // Another key, message or signature from the list.
        for (other_key, other_message, other_signature) in RFC_8032 {
            let (other_key, other_message) = (hex(other_key), hex(other_message));
            let other_signature = hex(other_signature);
            assert!(
                !ed25519_verify(&key, &message, &other_signature) || other_signature == signature
            );
            assert!(!ed25519_verify(&other_key, &message, &signature) || other_key == key);
            assert!(!ed25519_verify(&key, &other_message, &signature) || other_message == message);
        }
        for i in [0, 1, 17, 31, 32, 33, 50, 63] {
            let mut changed = signature.clone();
            changed[i] ^= 1 << (i % 8);
            assert!(
                !ed25519_verify(&key, &message, &changed),
                "signature byte {i}"
            );
        }
        for i in [0, 13, 31] {
            let mut changed = key.clone();
            changed[i] ^= 4;
            assert!(
                !ed25519_verify(&changed, &message, &signature),
                "key byte {i}"
            );
        }
        let mut longer = message.clone();
        longer.push(0);
        assert!(!ed25519_verify(&key, &longer, &signature));
    }
}

#[test]
fn refuses_keys_and_signatures_of_the_wrong_length() {
    let (key, message, signature) = RFC_8032[1];
    let (key, message, signature) = (hex(key), hex(message), hex(signature));
    assert!(ed25519_verify(&key, &message, &signature));
    assert!(!ed25519_verify(&key[..31], &message, &signature));
    assert!(!ed25519_verify(
        &[&key[..], &[0]].concat(),
        &message,
        &signature
    ));
    assert!(!ed25519_verify(&[], &message, &signature));
    assert!(!ed25519_verify(&key, &message, &signature[..63]));
    assert!(!ed25519_verify(
        &key,
        &message,
        &[&signature[..], &[0]].concat()
    ));
    assert!(!ed25519_verify(&key, &message, &[]));
    assert!(!ed25519_verify(
        &key,
        &message,
        &[signature.clone(), signature].concat()
    ));
}

/// L, the order of the base point, little-endian.
const L: &str = "edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010";

/// Adds two 32-byte little-endian numbers, which mustn't overflow.
fn add(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut carry = 0;
    let sum = a
        .iter()
        .zip(b)
        .map(|(&a, &b)| {
            let digit = u16::from(a) + u16::from(b) + carry;
            carry = digit >> 8;
            digit as u8
        })
        .collect();
    assert_eq!(carry, 0);
    sum
}

#[test]
fn refuses_s_that_is_not_below_l() {
    for (key, message, signature) in RFC_8032 {
        let (key, message, signature) = (hex(key), hex(message), hex(signature));
        let (r, s) = signature.split_at(32);
        // S + L would pass the check if S weren't required to be below L.
        for s in [add(s, &hex(L)), add(&add(s, &hex(L)), &hex(L)), hex(L)] {
            assert!(!ed25519_verify(&key, &message, &[r, &s].concat()));
        }
        let mut top_bit = s.to_vec();
        top_bit[31] |= 0x80;
        assert!(!ed25519_verify(&key, &message, &[r, &top_bit].concat()));
    }
    // L - 1 is allowed, even though it doesn't verify here.
    let mut below_l = hex(L);
    below_l[0] -= 1;
    let (key, _, signature) = RFC_8032[0];
    assert!(!ed25519_verify(
        &hex(key),
        b"",
        &[&hex(signature)[..32], &below_l].concat()
    ));
}

/// Points of small order, and encodings that aren't points or aren't
/// canonical.
const BAD_POINTS: [&str; 16] = [
    // The identity, order 1.
    "0100000000000000000000000000000000000000000000000000000000000000",
    // Order 2: y = -1.
    "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    // Order 4: y = 0.
    "0000000000000000000000000000000000000000000000000000000000000000",
    "0000000000000000000000000000000000000000000000000000000000000080",
    // Order 8.
    "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a",
    "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa",
    "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05",
    "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85",
    // x = 0 with the sign bit set.
    "0100000000000000000000000000000000000000000000000000000000000080",
    "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    // y = p, p + 1 and 2^255 - 1: y at least p.
    "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    // No x for these y: y = 2 and 7.
    "0200000000000000000000000000000000000000000000000000000000000000",
    "0700000000000000000000000000000000000000000000000000000000000000",
];

#[test]
fn refuses_bad_points_as_keys_or_r() {
    for (key, message, signature) in RFC_8032 {
        let (key, message, signature) = (hex(key), hex(message), hex(signature));
        for point in BAD_POINTS {
            let point = hex(point);
            assert!(!ed25519_verify(&point, &message, &signature));
            let signature = [&point[..], &signature[32..]].concat();
            assert!(!ed25519_verify(&key, &message, &signature));
        }
    }
    // The classic forgery for small-order keys: R = identity, S = 0.
    let identity = hex(BAD_POINTS[0]);
    let forgery = [&identity[..], &[0; 32]].concat();
    for point in BAD_POINTS {
        assert!(!ed25519_verify(&hex(point), b"anything", &forgery));
    }
}

/// Made by signing with an R or key that has the point of order 2 added, so
/// SB - hA - R is that point. Cofactored checks like ed25519-compact's and
/// libsodium's accept these, while ones that need SB - hA - R to be the
/// identity don't. The key in the first is ordinary.
#[test]
fn accepts_what_ed25519_compact_accepts_for_mixed_order_points() {
    for (key, message, signature) in [
        (
            "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c",
            "mixed-order R",
            "91e544d3d0241b89b430c61d1b0969c97bb22884f9fdb840d37d9a6e8b3a262b9f9fa8154eb65082866b54a528dd43e4e0e880dcc15f75b7f758b6bb7399f302",
        ),
        (
            "03b5939c1d63adf5410aaf84ecd13a066ab889514141846dbde11596ebb92dd3",
            "mixed-order key",
            "a5b7a4eb3772560d8f1f2681e317acc19c737620d7e5d9a06ecc5fefac41fb85d8197b15c985f6ee4e5833fdc957ad86a0f27f6ce0ec31c306935cbed6d72e05",
        ),
    ] {
        let (key, signature) = (hex(key), hex(signature));
        assert!(
            ed25519_verify(&key, message.as_bytes(), &signature),
            "{message}"
        );
        assert!(!ed25519_verify(&key, b"another message", &signature));
    }
}

const ZIPS: &str = "/private/tmp/claude-501/-Users-josiahhands-projects-justOnMac/f385eb71-372f-435d-8b70-451cdf2836d9/scratchpad/zips";

/// Checks a real download of Apple's graphics the way check_download does.
#[test]
#[ignore = "needs graphics.zip and graphics.zip.sig in ZIPS; run with --release --ignored"]
fn checks_the_real_graphics_download() {
    let data = std::fs::read(format!("{ZIPS}/graphics.zip")).unwrap();
    let text = std::fs::read_to_string(format!("{ZIPS}/graphics.zip.sig")).unwrap();
    let [signature, size] = text.split_whitespace().collect::<Vec<_>>()[..] else {
        panic!("{text:?}");
    };
    assert_eq!(size.parse(), Ok(data.len()));
    let key = base64_decode("KrO6vVqAJozBSnfrLuyhBU/Kfhg8klI8ftl7CQ2sV98=").unwrap();
    let signature = base64_decode(signature).unwrap();

    let start = std::time::Instant::now();
    assert!(ed25519_verify(&key, &data, &signature));
    let time = start.elapsed();
    println!("Checked {} bytes in {time:?}", data.len());
    if !cfg!(debug_assertions) {
        assert!(time.as_secs_f64() < 0.5, "{time:?}");
    }

    let mut changed = data;
    let middle = changed.len() / 2;
    changed[middle] ^= 1;
    assert!(!ed25519_verify(&key, &changed, &signature));
}

/// Checks a real download of Bridgeplay against the checksum in lib.rs.
#[test]
#[ignore = "needs Bridgeplay.zip in ZIPS; run with --release --ignored"]
fn checksums_the_real_bridgeplay_download() {
    let data = std::fs::read(format!("{ZIPS}/Bridgeplay.zip")).unwrap();
    let start = std::time::Instant::now();
    let checksum = sha256_hex(&data);
    println!("Checksummed {} bytes in {:?}", data.len(), start.elapsed());
    assert_eq!(
        checksum,
        "066a1966b709e1b9c91742a073e7ffbd752d2be72e1ae24fee88a4e5fc189988"
    );
}
