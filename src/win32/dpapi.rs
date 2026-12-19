//! DPAPI 凭据加解密：把 `tasks.toml` 里的明文口令换成「只有本机解得开」的密文。
//!
//! 用途单一：`[users]` 的 `password_encrypted` 字段。加密后的配置可以放心备份、
//! 放进只读共享目录、被无关人员读到——密文离开本机即成废数据。
//!
//! ## 为什么固定用 `CRYPTPROTECT_LOCAL_MACHINE`
//!
//! DPAPI 默认（不带该标志）把密钥绑定到「当前用户 + 本机」，而本服务以 Local System
//! 运行、加密命令由管理员在自己的交互会话里执行，两者是**不同用户**。若用默认 scope，
//! 服务启动任务时必然解不开自己的配置。带 `LOCAL_MACHINE` 后密钥绑定机器，服务与
//! 管理员都能解密，代价是**本机任意用户均可解密**——这与"配置文件对本机用户可读"
//! 的现状相比并未变差，防护目标仍是「配置被拷到别处」。
//!
//! `CRYPTPROTECT_UI_FORBIDDEN` 让 DPAPI 在需要交互（输入 PIN/口令）时直接失败而非弹窗，
//! 服务进程没有桌面，弹窗只会挂死。
//!
//! ## 边界说明
//!
//! 这是**静态防护**：它把「读文件即得口令」变成「必须在本机以可访问 DPAPI 的身份主动解密」。
//! 不防服务进程被攻破后从内存读取明文（服务本来就要拿明文去 `LogonUserW`）。
//! 换机器、重装系统、或本机 DPAPI 主密钥被重置后，旧密文无法解密，需重新生成。

use std::ptr::null;

use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN,
    CRYPT_INTEGER_BLOB,
};

/// 加密/解密统一标志：机器范围 + 禁止交互提示。
const DPAPI_FLAGS: u32 = CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN;

/// DPAPI 加解密失败的原因。
#[derive(Debug, thiserror::Error)]
pub(crate) enum DpapiError {
    #[error("密文不是合法的 base64: {0}")]
    Base64(String),
    #[error("DPAPI 加密失败，Win32 错误码 {0}")]
    Protect(u32),
    #[error(
        "DPAPI 解密失败，Win32 错误码 {0}（密文由另一台机器或未使用机器范围加密时无法解开，需在本机重新生成）"
    )]
    Unprotect(u32),
    #[error("解密结果不是合法的 UTF-8")]
    NotUtf8,
}

/// 加密口令并返回可直接写入 `password_encrypted` 的 base64 密文。
pub(crate) fn protect_to_base64(plaintext: &str) -> Result<String, DpapiError> {
    let cipher = protect(plaintext.as_bytes())?;
    Ok(base64_encode(&cipher))
}

/// 解密 `password_encrypted` 字段：先 base64 解码，再做 DPAPI 解密。
pub(crate) fn unprotect_from_base64(encoded: &str) -> Result<String, DpapiError> {
    let cipher = base64_decode(encoded).map_err(DpapiError::Base64)?;
    let plain = unprotect(&cipher)?;
    String::from_utf8(plain).map_err(|_| DpapiError::NotUtf8)
}

/// 只做格式检查（base64 合法且解出非空字节），**不做 DPAPI 解密**。
///
/// 供配置结构校验使用：格式错误是「配置写错了」，任何机器上都该 fail fast；
/// 能不能解开则取决于本机 DPAPI 主密钥，换机器会变，因此不在启动路径上判定。
pub(crate) fn check_encrypted_format(encoded: &str) -> Result<(), DpapiError> {
    let bytes = base64_decode(encoded).map_err(DpapiError::Base64)?;
    if bytes.is_empty() {
        return Err(DpapiError::Base64("密文为空".to_string()));
    }
    Ok(())
}

/// `CryptProtectData` 封装：入参为原始明文字节，返回 DPAPI 密文。
fn protect(plaintext: &[u8]) -> Result<Vec<u8>, DpapiError> {
    // 空口令在 DPAPI 中同样可加密（cbData=0 且 pbData 非空指针），
    // 但真正要拦的是「用户忘了填」，那属于配置校验的事，不在这里判。
    let mut input = CRYPT_INTEGER_BLOB {
        cbData: plaintext.len() as u32,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };

    let ok = unsafe {
        CryptProtectData(
            &mut input as *mut _,
            null(),
            null(),
            null(),
            null(),
            DPAPI_FLAGS,
            &mut output,
        )
    };
    if ok == 0 {
        // 立即取错误码：后续任何 Win32 调用都可能覆盖 GetLastError
        return Err(DpapiError::Protect(unsafe { GetLastError() }));
    }

    let cipher = copy_and_free(output);
    Ok(cipher)
}

/// `CryptUnprotectData` 封装：入参为 DPAPI 密文，返回原始明文字节。
fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, DpapiError> {
    let mut input = CRYPT_INTEGER_BLOB {
        cbData: cipher.len() as u32,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };

    let ok = unsafe {
        CryptUnprotectData(
            &mut input as *mut _,
            std::ptr::null_mut(),
            null(),
            null(),
            null(),
            DPAPI_FLAGS,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(DpapiError::Unprotect(unsafe { GetLastError() }));
    }

    Ok(copy_and_free(output))
}

/// 拷出 DPAPI 分配的输出缓冲并 `LocalFree` 释放。
///
/// DPAPI 用 `LocalAlloc` 分配输出，必须由调用方 `LocalFree`；不释放就是每次
/// 解密一处内存泄漏（任务每次执行都要解密一次，长期运行会累积）。
fn copy_and_free(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    if blob.pbData.is_null() || blob.cbData == 0 {
        // 空结果也要释放（pbData 可能非空但 cbData=0 的边界情况）
        if !blob.pbData.is_null() {
            unsafe {
                LocalFree(blob.pbData as *mut _);
            }
        }
        return Vec::new();
    }

    let bytes = unsafe { std::slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec() };
    unsafe {
        LocalFree(blob.pbData as *mut _);
    }
    bytes
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// 标准 base64（RFC 4648，带 `=` 填充）。
///
/// 不引入 `base64` crate：全项目只用这一处，30 行自实现换掉一个新依赖更划算，
/// 且编码规则由单元测试固化。
fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(B64_ALPHABET[(triple >> 18) as usize & 0x3f] as char);
        out.push(B64_ALPHABET[(triple >> 12) as usize & 0x3f] as char);
        // 不足 3 字节的尾部用 '=' 补齐，解码端据此判断有效字节数
        out.push(if chunk.len() > 1 {
            B64_ALPHABET[(triple >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_ALPHABET[triple as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

/// base64 解码：容忍空白（配置文件里长密文可能被手动折行），其余非法字符一律拒绝。
fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(input.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    let mut padding = 0usize;

    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                padding += 1;
                continue;
            }
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            other => {
                return Err(format!("非法字符 {:?}", other as char));
            }
        };

        if padding > 0 {
            return Err("填充符 '=' 之后仍有数据".to_string());
        }

        acc = (acc << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            buf.push((acc >> bits) as u8);
        }
    }

    if padding > 2 {
        return Err("填充符数量超过 2 个".to_string());
    }
    // 末尾残留的不足一个字节的位必须是 0，否则说明密文被截断或篡改
    if bits > 0 && (acc & ((1 << bits) - 1)) != 0 {
        return Err("末尾存在非零填充位".to_string());
    }

    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base64_vectors() {
        // RFC 4648 测试向量：覆盖三种尾部长度
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn test_base64_roundtrip_all_byte_values() {
        let data: Vec<u8> = (0..=255u8).collect();
        let encoded = base64_encode(&data);
        assert_eq!(base64_decode(&encoded).unwrap(), data);
    }

    #[test]
    fn test_base64_decode_tolerates_whitespace_and_rejects_junk() {
        assert_eq!(base64_decode("Zm9v\nYmFy").unwrap(), b"foobar");
        assert_eq!(base64_decode("  Zm9v  ").unwrap(), b"foo");
        assert!(base64_decode("Zm9v$mFy").is_err());
        assert!(base64_decode("Zg===").is_err());
    }

    /// DPAPI 是本机真实调用（不需要任何权限），可在 Windows 上直接跑往返。
    #[test]
    fn test_dpapi_roundtrip() {
        let plain = "P@ssw0rd-测试-🔒";
        let cipher = protect_to_base64(plain).expect("加密应成功");
        assert_ne!(cipher, plain);
        // 密文里不应出现明文片段（哪怕 base64 后也不该直接可读）
        assert!(!cipher.contains("P@ssw0rd"));

        let back = unprotect_from_base64(&cipher).expect("解密应成功");
        assert_eq!(back, plain);
    }

    #[test]
    fn test_dpapi_rejects_invalid_base64_and_foreign_ciphertext() {
        assert!(matches!(
            unprotect_from_base64("not base64!"),
            Err(DpapiError::Base64(_))
        ));
        // 合法 base64 但内容不是 DPAPI 密文 → 解密失败而不是 panic
        assert!(matches!(
            unprotect_from_base64(&base64_encode(b"hello world")),
            Err(DpapiError::Unprotect(_))
        ));
    }
}
