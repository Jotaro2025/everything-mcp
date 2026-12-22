//! sha256.rs — 手写 SHA-256（FIPS 180-4）与鉴权令牌的哈希存储格式。
//!
//! 为什么手写而不是 BCrypt FFI：项目硬性要求零第三方 DLL，依赖只有
//! serde/serde_json/regex/windows-sys。BCrypt 需要新增 windows-sys 的
//! Win32_Security_Cryptography 功能与一串 FFI 调用（打开算法句柄、
//! 销毁句柄、错误码处理），攻击面与出错面都比这 100 行纯计算大；
//! SHA-256 是无秘密依赖的公开算法（输入是调用方给的令牌，输出是
//! 要比对的摘要），实现正确性由 NIST 测试向量钉死即可。
//!
//! 令牌存储格式：`sha256:<64 位小写十六进制>`。INI 与内存状态里只存
//! 这个形式，明文令牌只在「用户在设置页输入」与「客户端发来 Bearer
//! 头」两个瞬间存在。旧版 INI 里的明文在读入时被 [`normalize_stored`]
//! 就地转成哈希形式，下一次 PM_SAVE_SETTINGS 写回即完成迁移 ——
//! 迁移不需要用户改客户端配置，同一个令牌照常可用。
//!
//! 注意：恰好长得像 `sha256:<64 hex>` 的明文令牌会被当成已哈希值
//! 解释，这是保留前缀的代价（概率上可忽略，文档里注明即可）。

/// 存储形式的前缀。带此前缀且其后是合法 64 位十六进制的值视为已哈希。
pub const STORED_PREFIX: &str = "sha256:";

const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// 计算 SHA-256 摘要。输入长度无上限（调用方传的是令牌，头部大小
/// 已在 HTTP 层封顶）；长度字段按 FIPS 180-4 用 64 位比特数。
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    // 填充：0x80 + 零字节 + 64 位大端比特长度，总长对齐到 64 字节。
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(v);
        }
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// 摘要转 64 位小写十六进制。
pub fn to_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for byte in digest {
        s.push(HEX[(byte >> 4) as usize] as char);
        s.push(HEX[(byte & 0x0f) as usize] as char);
    }
    s
}

/// 解析 64 位十六进制（大小写均可）为摘要；形状不对返回 None。
pub fn from_hex(s: &str) -> Option<[u8; 32]> {
    let bytes = s.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = (nibble(bytes[i * 2])? << 4) | nibble(bytes[i * 2 + 1])?;
    }
    Some(out)
}

/// 明文令牌 → 存储形式 `sha256:<hex>`。
pub fn hash_token(plaintext: &str) -> String {
    format!("{}{}", STORED_PREFIX, to_hex(&sha256(plaintext.as_bytes())))
}

/// 把读到的配置值规范化为存储形式：
///   - 空 / 纯空白 → None（未启用鉴权，与旧行为一致）；
///   - 已是 `sha256:<64 hex>` → 原样（十六进制统一小写）；
///   - 其它（旧版明文）→ 当场哈希，调用方下一次写回即完成迁移。
pub fn normalize_stored(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    if let Some(hex) = v.strip_prefix(STORED_PREFIX) {
        if let Some(digest) = from_hex(hex) {
            return Some(format!("{}{}", STORED_PREFIX, to_hex(&digest)));
        }
    }
    Some(hash_token(v))
}

/// 从存储形式取出摘要字节。形状不对（不该发生：状态只经
/// [`normalize_stored`] 进入）返回 None，调用方按 fail-closed 处理。
pub fn stored_digest(stored: &str) -> Option<[u8; 32]> {
    from_hex(stored.strip_prefix(STORED_PREFIX)?)
}

/// 定长摘要的常数时间比较。两边都是 32 字节，不存在旧 `ct_eq`
/// 按明文长度循环的「长度泄漏」—— 循环次数与令牌内容/长度无关。
pub fn digest_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// 校验客户端发来的明文令牌是否匹配存储形式。先哈希再比摘要：
/// 比较耗时与明文长度无关（哈希本身的耗时只取决于攻击者自己
/// 发来的长度，不泄漏期望值的信息）。
pub fn verify_token(provided: &str, stored: &str) -> bool {
    match stored_digest(stored) {
        Some(expected) => digest_eq(&sha256(provided.as_bytes()), &expected),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_of(data: &[u8]) -> String {
        to_hex(&sha256(data))
    }

    #[test]
    fn nist_test_vectors() {
        // FIPS 180-4 / NIST CAVP 公开向量。
        assert_eq!(
            hex_of(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_of(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56 字节：填充恰好跨到第二个块（边界用例）。
        assert_eq!(
            hex_of(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 112 字节：多块。
        assert_eq!(
            hex_of(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmno\
                  ijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            ),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
        // 填充边界：55 字节恰好一块、56 字节溢到两块、64 字节整块、
        // 119 字节两块边界。期望值与参考实现（Python hashlib）核对过。
        for (n, expected) in [
            (
                55usize,
                "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
            ),
            (
                56,
                "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a",
            ),
            (
                64,
                "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb",
            ),
            (
                119,
                "31eba51c313a5c08226adf18d4a359cfdfd8d2e816b13f4af952f7ea6584dcfb",
            ),
            (
                1000,
                "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3",
            ),
        ] {
            assert_eq!(hex_of(&vec![b'a'; n]), expected, "len={n}");
        }
    }

    #[test]
    fn hex_roundtrip_and_rejects_bad_shapes() {
        let d = sha256(b"token");
        assert_eq!(from_hex(&to_hex(&d)), Some(d));
        assert_eq!(from_hex(&to_hex(&d).to_uppercase()), Some(d));
        assert_eq!(from_hex(""), None);
        assert_eq!(from_hex(&"a".repeat(63)), None);
        assert_eq!(from_hex(&"a".repeat(65)), None);
        assert_eq!(from_hex(&"g".repeat(64)), None);
    }

    #[test]
    fn normalize_migrates_plaintext_and_keeps_hash() {
        // 旧版明文：读入即哈希，同一个令牌照常校验通过。
        let stored = normalize_stored("secret-token-123").unwrap();
        assert!(stored.starts_with(STORED_PREFIX));
        assert!(!stored.contains("secret"));
        assert!(verify_token("secret-token-123", &stored));
        assert!(!verify_token("secret-token-124", &stored));
        assert!(!verify_token("", &stored));

        // 已哈希：原样保留（幂等），大小写十六进制统一小写。
        assert_eq!(normalize_stored(&stored).as_deref(), Some(stored.as_str()));
        let upper = format!("{}{}", STORED_PREFIX, to_hex(&sha256(b"x")).to_uppercase());
        assert_eq!(
            normalize_stored(&upper).as_deref(),
            Some(hash_token("x").as_str())
        );

        // 前缀像但十六进制不合法 → 按明文处理（哈希之），不误判为已哈希。
        let fake = format!("{}not-hex", STORED_PREFIX);
        assert!(verify_token(&fake, &normalize_stored(&fake).unwrap()));

        // 空 = 未启用。
        assert_eq!(normalize_stored(""), None);
        assert_eq!(normalize_stored("   "), None);
    }

    #[test]
    fn verify_rejects_malformed_stored_value() {
        // 存储值形状不对时 fail-closed，绝不放行。
        assert!(!verify_token("anything", ""));
        assert!(!verify_token("anything", "plaintext"));
        assert!(!verify_token("anything", "sha256:zz"));
    }
}
