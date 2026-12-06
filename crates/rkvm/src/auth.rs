//! 认证：None（1）/ VNC 密码（2，DES 挑战应答）/ Apple Remote Desktop（30，DH 密钥交换 + AES 加密账号密码）。
//!
//! 只做计算，不碰网络：握手流程在 `lib.rs` 里，这里的函数都能用固定输入做单元测试。
use crate::AuthFailed;
use anyhow::{bail, Result};
use num_bigint::BigUint;

/// 安全类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityType {
    None,
    Vnc,
    Ard,
    Other(u8),
}

impl SecurityType {
    pub fn from_u8(v: u8) -> SecurityType {
        match v {
            1 => SecurityType::None,
            2 => SecurityType::Vnc,
            30 => SecurityType::Ard,
            other => SecurityType::Other(other),
        }
    }

    pub fn code(&self) -> u8 {
        match self {
            SecurityType::None => 1,
            SecurityType::Vnc => 2,
            SecurityType::Ard => 30,
            SecurityType::Other(v) => *v,
        }
    }

    /// 人话名字（报错 / probe 输出用）
    pub fn label(&self) -> String {
        match self {
            SecurityType::None => "None（无认证）".into(),
            SecurityType::Vnc => "VNC 密码".into(),
            SecurityType::Ard => "ARD（macOS 账号密码）".into(),
            SecurityType::Other(5) => "RA2（RealVNC，不支持）".into(),
            SecurityType::Other(6) => "RA2ne（RealVNC，不支持）".into(),
            SecurityType::Other(16) => "Tight（不支持）".into(),
            SecurityType::Other(18) => "TLS（不支持）".into(),
            SecurityType::Other(19) => "VeNCrypt（不支持）".into(),
            SecurityType::Other(v @ (33 | 35 | 36)) => format!("Apple 私有类型 {v}（不支持）"),
            SecurityType::Other(v) => format!("类型 {v}（不支持）"),
        }
    }
}

/// 账号密码：ARD 两个都要，VNC 密码认证只用 password，None 都不用
#[derive(Clone, Default)]
pub struct Credentials {
    pub username: Option<String>,
    pub password: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .finish()
    }
}

/// 从服务端提供的类型里挑一个：指定了就只用它；没指定时有账号用 ARD，有密码用 VNC 密码，否则 None
pub fn choose(
    offered: &[SecurityType],
    prefer: Option<SecurityType>,
    cred: &Credentials,
) -> Result<SecurityType> {
    let names = || {
        offered
            .iter()
            .map(|t| t.label())
            .collect::<Vec<_>>()
            .join("、")
    };
    if let Some(p) = prefer {
        if offered.contains(&p) {
            return Ok(p);
        }
        return Err(AuthFailed(format!(
            "服务端不支持 {} 认证，它提供的是：{}",
            p.label(),
            names()
        ))
        .into());
    }
    let has_user = cred.username.as_deref().is_some_and(|u| !u.is_empty());
    let has_pass = cred.password.is_some();
    if has_user && has_pass && offered.contains(&SecurityType::Ard) {
        return Ok(SecurityType::Ard);
    }
    if has_pass && offered.contains(&SecurityType::Vnc) {
        return Ok(SecurityType::Vnc);
    }
    if offered.contains(&SecurityType::None) {
        return Ok(SecurityType::None);
    }
    if offered.contains(&SecurityType::Ard) {
        return Err(AuthFailed("服务端要求 ARD 认证（macOS 屏幕共享）：需要填写 mac 上的登录账号（username）和密码（password）".into()).into());
    }
    if offered.contains(&SecurityType::Vnc) {
        return Err(AuthFailed("服务端要求 VNC 密码：需要填写 password".into()).into());
    }
    Err(AuthFailed(format!(
        "服务端提供的认证方式都不支持：{}（支持 None / VNC 密码 / ARD）",
        names()
    ))
    .into())
}

/// VNC 密码认证：密码取前 8 个字节（不足补 0），每个字节按位反转作为 DES 密钥，加密 16 字节挑战
pub fn vnc_response(password: &str, challenge: &[u8; 16]) -> [u8; 16] {
    use des::cipher::{BlockEncrypt, KeyInit};
    let mut key = [0u8; 8];
    for (i, b) in password.as_bytes().iter().take(8).enumerate() {
        key[i] = b.reverse_bits();
    }
    let cipher = des::Des::new_from_slice(&key).expect("DES 密钥 8 字节");
    let mut out = *challenge;
    for chunk in out.chunks_mut(8) {
        cipher.encrypt_block(des::cipher::generic_array::GenericArray::from_mut_slice(
            chunk,
        ));
    }
    out
}

/// ARD 认证的服务端参数
#[derive(Debug, Clone)]
pub struct ArdParams {
    pub generator: BigUint,
    /// 素数与公钥的字节长度
    pub key_len: usize,
    pub prime: BigUint,
    pub server_public: BigUint,
}

/// 大整数按大端写成固定长度（左侧补 0）
fn to_fixed(n: &BigUint, len: usize) -> Vec<u8> {
    let b = n.to_bytes_be();
    let mut out = vec![0u8; len.saturating_sub(b.len())];
    out.extend_from_slice(&b[b.len().saturating_sub(len)..]);
    out
}

/// ARD 应答：`AES-128-ECB(MD5(共享密钥), 用户名[64] ‖ 密码[64])` ‖ 客户端公钥。
/// `private` 是客户端 DH 私钥（随机，key_len 字节）；`filler` 是 128 字节随机填充（账号密码 \0 之后的部分）
pub fn ard_response(
    p: &ArdParams,
    username: &str,
    password: &str,
    private: &[u8],
    filler: &[u8; 128],
) -> Result<Vec<u8>> {
    use aes::cipher::{BlockEncrypt, KeyInit};
    use md5::{Digest, Md5};
    if username.len() > 63 || password.len() > 63 {
        bail!("ARD 认证的账号和密码各自最多 63 个字节");
    }
    if p.key_len == 0 || p.key_len > 1024 {
        bail!("服务端给的 ARD 密钥长度不合理：{}", p.key_len);
    }
    let x = BigUint::from_bytes_be(private);
    let client_public = p.generator.modpow(&x, &p.prime);
    let shared = p.server_public.modpow(&x, &p.prime);
    let key = Md5::digest(to_fixed(&shared, p.key_len));

    let mut cred = *filler;
    cred[..username.len()].copy_from_slice(username.as_bytes());
    cred[username.len()] = 0;
    cred[64..64 + password.len()].copy_from_slice(password.as_bytes());
    cred[64 + password.len()] = 0;

    let aes = aes::Aes128::new_from_slice(&key).expect("MD5 摘要 16 字节");
    for chunk in cred.chunks_mut(16) {
        aes.encrypt_block(aes::cipher::generic_array::GenericArray::from_mut_slice(
            chunk,
        ));
    }
    let mut out = cred.to_vec();
    out.extend(to_fixed(&client_public, p.key_len));
    Ok(out)
}

/// 随机字节（DH 私钥、填充）
pub fn random_bytes(n: usize) -> Result<Vec<u8>> {
    let mut v = vec![0u8; n];
    getrandom::getrandom(&mut v).map_err(|e| anyhow::anyhow!("取随机数失败：{e}"))?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vnc_des_matches_known_vector() {
        // 参考值：openssl enc -des-ecb -K 0e86ceceeef64e26（"password" 逐字节位反转）-nopad，挑战 00..0f
        let challenge: [u8; 16] = std::array::from_fn(|i| i as u8);
        let r = vnc_response("password", &challenge);
        assert_eq!(
            r,
            [
                0xb8, 0x66, 0x92, 0x41, 0x25, 0xc8, 0xee, 0xbb, 0x9d, 0xeb, 0xc1, 0xdb, 0x61, 0xc5,
                0x38, 0xe2
            ]
        );
        // 超过 8 个字符的部分被忽略
        assert_eq!(
            vnc_response("password-long", &[7u8; 16]),
            vnc_response("password", &[7u8; 16])
        );
        assert_ne!(
            vnc_response("passwore", &[7u8; 16]),
            vnc_response("password", &[7u8; 16])
        );
    }

    #[test]
    fn ard_response_round_trips_with_server_side_math() {
        use aes::cipher::{BlockDecrypt, KeyInit};
        use md5::{Digest, Md5};
        // 小参数：p = 2^127 - 1（素数），g = 2，key_len = 16
        let prime = (BigUint::from(1u8) << 127u32) - BigUint::from(1u8);
        let g = BigUint::from(2u8);
        let server_private = BigUint::from(0x1234_5678_9abc_def0u64);
        let server_public = g.modpow(&server_private, &prime);
        let p = ArdParams {
            generator: g,
            key_len: 16,
            prime: prime.clone(),
            server_public,
        };
        let client_private = [0x42u8; 16];
        let filler = [0xAAu8; 128];
        let resp = ard_response(&p, "tester", "s3cret", &client_private, &filler).unwrap();
        assert_eq!(resp.len(), 128 + 16);

        // 服务端：用客户端公钥算共享密钥 → 解密 → 取出账号密码
        let client_public = BigUint::from_bytes_be(&resp[128..]);
        let shared = client_public.modpow(&server_private, &prime);
        let key = Md5::digest(to_fixed(&shared, 16));
        let aes = aes::Aes128::new_from_slice(&key).unwrap();
        let mut cred = resp[..128].to_vec();
        for chunk in cred.chunks_mut(16) {
            aes.decrypt_block(aes::cipher::generic_array::GenericArray::from_mut_slice(
                chunk,
            ));
        }
        let cstr = |b: &[u8]| {
            String::from_utf8(b[..b.iter().position(|c| *c == 0).unwrap()].to_vec()).unwrap()
        };
        assert_eq!(cstr(&cred[..64]), "tester");
        assert_eq!(cstr(&cred[64..]), "s3cret");
        // \0 之后保留随机填充
        assert_eq!(cred[10], 0xAA);
    }

    #[test]
    fn chooses_auth_by_credentials() {
        use SecurityType as T;
        let both = Credentials {
            username: Some("tester".into()),
            password: Some("x".into()),
        };
        let pass = Credentials {
            username: None,
            password: Some("x".into()),
        };
        let none = Credentials::default();
        assert_eq!(
            choose(&[T::Ard, T::Other(33)], None, &both).unwrap(),
            T::Ard
        );
        assert_eq!(choose(&[T::Vnc, T::Ard], None, &pass).unwrap(), T::Vnc);
        assert_eq!(choose(&[T::None, T::Vnc], None, &none).unwrap(), T::None);
        assert!(choose(&[T::Ard, T::Other(33)], None, &none)
            .unwrap_err()
            .to_string()
            .contains("ARD"));
        assert!(choose(&[T::Other(33)], Some(T::Ard), &both)
            .unwrap_err()
            .to_string()
            .contains("Apple 私有类型 33"));
    }

    #[test]
    fn preferred_type_not_offered_is_an_auth_failure() {
        use SecurityType as T;
        let cred = Credentials::default();
        let e = choose(&[T::Vnc], Some(T::Ard), &cred).unwrap_err();
        assert!(e.downcast_ref::<AuthFailed>().is_some());
        assert!(e.to_string().contains("服务端不支持"));
    }

    #[test]
    fn fixed_width_pads_left() {
        assert_eq!(to_fixed(&BigUint::from(0x0102u16), 4), vec![0, 0, 1, 2]);
    }
}
