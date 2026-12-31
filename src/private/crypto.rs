//! 纯享版密码学基础：Windows CNG（bcrypt）实现 ECDH/ECDSA/AES-256-GCM 与随机数，
//! Windows DPAPI 保护本地私钥；HMAC-SHA256 / HKDF / PBKDF2 基于项目内置 SHA-256 纯 Rust 实现。
//! 不引入任何第三方依赖。

use crate::protocol::Sha256;

/* ============================== 编码与常量时间工具 ============================== */

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_decode(text: &str) -> Result<Vec<u8>, String> {
    let raw = text.trim().as_bytes();
    if raw.len() % 2 != 0 {
        return Err("invalid hex length".to_string());
    }
    fn val(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    let mut i = 0;
    while i < raw.len() {
        let hi = val(raw[i]).ok_or_else(|| "invalid hex character".to_string())?;
        let lo = val(raw[i + 1]).ok_or_else(|| "invalid hex character".to_string())?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

/// 常量时间比较，避免通过比较耗时推测 MAC / 校验值。
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

pub fn ct_eq_str(a: &str, b: &str) -> bool {
    ct_eq(a.as_bytes(), b.as_bytes())
}

/* ============================== HMAC / HKDF / PBKDF2 ============================== */

const SHA256_BLOCK: usize = 64;

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; SHA256_BLOCK];
    if key.len() > SHA256_BLOCK {
        let h = sha256(key);
        k[..32].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; SHA256_BLOCK];
    let mut opad = [0x5cu8; SHA256_BLOCK];
    for i in 0..SHA256_BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(data);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(&inner_hash);
    outer.finalize()
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

/// RFC 5869 HKDF-SHA256（extract + expand）。
pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8], len: usize) -> Vec<u8> {
    let zeros = [0u8; 32];
    let salt_used: &[u8] = if salt.is_empty() { &zeros } else { salt };
    let prk = hmac_sha256(salt_used, ikm);
    let mut out = Vec::with_capacity(len);
    let mut prev: Vec<u8> = Vec::new();
    let mut counter: u8 = 1;
    while out.len() < len {
        let mut msg = Vec::with_capacity(prev.len() + info.len() + 1);
        msg.extend_from_slice(&prev);
        msg.extend_from_slice(info);
        msg.push(counter);
        let t = hmac_sha256(&prk, &msg);
        out.extend_from_slice(&t);
        prev = t.to_vec();
        counter = counter.wrapping_add(1);
    }
    out.truncate(len);
    out
}

/// PBKDF2-HMAC-SHA256（用于主密码慢哈希）。
pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, dk_len: usize) -> Vec<u8> {
    let iterations = iterations.max(1);
    let mut out = Vec::with_capacity(dk_len);
    let mut block_index: u32 = 1;
    while out.len() < dk_len {
        let mut msg = Vec::with_capacity(salt.len() + 4);
        msg.extend_from_slice(salt);
        msg.extend_from_slice(&block_index.to_be_bytes());
        let mut u = hmac_sha256(password, &msg);
        let mut t = u;
        for _ in 1..iterations {
            u = hmac_sha256(password, &u);
            for i in 0..32 {
                t[i] ^= u[i];
            }
        }
        out.extend_from_slice(&t);
        block_index = block_index.saturating_add(1);
    }
    out.truncate(dk_len);
    out
}

/* ============================== Windows CNG / DPAPI ============================== */

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::ptr;

    type NtStatus = i32;

    #[repr(C)]
    struct BcryptBufferDesc {
        ul_version: u32,
        c_buffers: u32,
        p_buffers: *mut c_void,
    }

    #[repr(C)]
    struct BcryptAuthCipherInfo {
        cb_size: u32,
        info_version: u32,
        nonce: *mut u8,
        nonce_len: u32,
        auth_data: *mut u8,
        auth_data_len: u32,
        tag: *mut u8,
        tag_len: u32,
        mac_context: *mut u8,
        mac_context_len: u32,
        aad: u32,
        data_len: u64,
        flags: u32,
    }

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptOpenAlgorithmProvider(
            ph_algorithm: *mut *mut c_void,
            psz_algorithm: *const u16,
            psz_implementation: *const u16,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptCloseAlgorithmProvider(h_algorithm: *mut c_void, dw_flags: u32) -> NtStatus;
        fn BCryptGenRandom(
            h_algorithm: *mut c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptGenerateKeyPair(
            h_algorithm: *mut c_void,
            ph_key: *mut *mut c_void,
            dw_length: u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptFinalizeKeyPair(h_key: *mut c_void, dw_flags: u32) -> NtStatus;
        fn BCryptExportKey(
            h_key: *mut c_void,
            h_export_key: *mut c_void,
            psz_blob_type: *const u16,
            pb_output: *mut u8,
            cb_output: u32,
            pcb_result: *mut u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptImportKeyPair(
            h_algorithm: *mut c_void,
            h_import_key: *mut c_void,
            psz_blob_type: *const u16,
            ph_key: *mut *mut c_void,
            pb_input: *mut u8,
            cb_input: u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptDestroyKey(h_key: *mut c_void) -> NtStatus;
        fn BCryptSignHash(
            h_key: *mut c_void,
            p_padding_info: *mut c_void,
            pb_hash: *mut u8,
            cb_hash: u32,
            pb_signature: *mut u8,
            cb_signature: u32,
            pcb_result: *mut u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptVerifySignature(
            h_key: *mut c_void,
            p_padding_info: *mut c_void,
            pb_hash: *mut u8,
            cb_hash: u32,
            pb_signature: *mut u8,
            cb_signature: u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptSecretAgreement(
            h_priv_key: *mut c_void,
            h_pub_key: *mut c_void,
            ph_secret: *mut *mut c_void,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptDeriveKey(
            h_shared_secret: *mut c_void,
            pwsz_kdf: *const u16,
            p_parameter_list: *mut BcryptBufferDesc,
            pb_derived_key: *mut u8,
            cb_derived_key: u32,
            pcb_result: *mut u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptDestroySecret(h_secret: *mut c_void) -> NtStatus;
        fn BCryptSetProperty(
            h_object: *mut c_void,
            psz_property: *const u16,
            pb_input: *mut u8,
            cb_input: u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptGenerateSymmetricKey(
            h_algorithm: *mut c_void,
            ph_key: *mut *mut c_void,
            pb_key_object: *mut u8,
            cb_key_object: u32,
            pb_secret: *mut u8,
            cb_secret: u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptEncrypt(
            h_key: *mut c_void,
            pb_input: *mut u8,
            cb_input: u32,
            p_padding_info: *mut c_void,
            pb_iv: *mut u8,
            cb_iv: u32,
            pb_output: *mut u8,
            cb_output: u32,
            pcb_result: *mut u32,
            dw_flags: u32,
        ) -> NtStatus;
        fn BCryptDecrypt(
            h_key: *mut c_void,
            pb_input: *mut u8,
            cb_input: u32,
            p_padding_info: *mut c_void,
            pb_iv: *mut u8,
            cb_iv: u32,
            pb_output: *mut u8,
            cb_output: u32,
            pcb_result: *mut u32,
            dw_flags: u32,
        ) -> NtStatus;
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn nt_err(op: &str, status: NtStatus) -> String {
        format!("{op} failed (NTSTATUS 0x{:08X})", status as u32)
    }

    /// 算法提供者句柄的 RAII 包装。
    struct Alg(*mut c_void);
    impl Drop for Alg {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    BCryptCloseAlgorithmProvider(self.0, 0);
                }
            }
        }
    }

    fn open_alg(name: &str) -> Result<Alg, String> {
        let mut h: *mut c_void = ptr::null_mut();
        let st = unsafe { BCryptOpenAlgorithmProvider(&mut h, wide(name).as_ptr(), ptr::null(), 0) };
        if st < 0 || h.is_null() {
            return Err(nt_err(&format!("BCryptOpenAlgorithmProvider({name})"), st));
        }
        Ok(Alg(h))
    }

    pub fn random_bytes(len: usize) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; len];
        if len == 0 {
            return Ok(buf);
        }
        // BCRYPT_USE_SYSTEM_PREFERRED_RNG = 0x00000002
        let st = unsafe { BCryptGenRandom(ptr::null_mut(), buf.as_mut_ptr(), len as u32, 0x2) };
        if st < 0 {
            return Err(nt_err("BCryptGenRandom", st));
        }
        Ok(buf)
    }

    /* ---------- ECC 密钥 ---------- */

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum EccAlg {
        EcdhP256,
        EcdsaP256,
    }

    impl EccAlg {
        fn provider(self) -> &'static str {
            match self {
                EccAlg::EcdhP256 => "ECDH_P256",
                EccAlg::EcdsaP256 => "ECDSA_P256",
            }
        }
    }

    pub struct EccKey {
        pub alg: EccAlg,
        handle: *mut c_void,
    }
    // BCrypt 密钥句柄本身可跨线程共享使用（内部同步），由我们保证不并发修改
    unsafe impl Send for EccKey {}
    unsafe impl Sync for EccKey {}

    impl Drop for EccKey {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    BCryptDestroyKey(self.handle);
                }
            }
        }
    }

    pub fn generate_ecc(alg: EccAlg) -> Result<EccKey, String> {
        let provider = open_alg(alg.provider())?;
        let mut h_key: *mut c_void = ptr::null_mut();
        let st = unsafe { BCryptGenerateKeyPair(provider.0, &mut h_key, 256, 0) };
        if st < 0 || h_key.is_null() {
            return Err(nt_err("BCryptGenerateKeyPair", st));
        }
        let st = unsafe { BCryptFinalizeKeyPair(h_key, 0) };
        if st < 0 {
            unsafe {
                BCryptDestroyKey(h_key);
            }
            return Err(nt_err("BCryptFinalizeKeyPair", st));
        }
        Ok(EccKey { alg, handle: h_key })
    }

    pub fn export_ecc(key: &EccKey, private: bool) -> Result<Vec<u8>, String> {
        let blob_type = if private { "ECCPRIVATEBLOB" } else { "ECCPUBLICBLOB" };
        let mut buf = vec![0u8; 512];
        let mut written: u32 = 0;
        let st = unsafe {
            BCryptExportKey(
                key.handle,
                ptr::null_mut(),
                wide(blob_type).as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut written,
                0,
            )
        };
        if st < 0 {
            return Err(nt_err("BCryptExportKey", st));
        }
        buf.truncate(written as usize);
        Ok(buf)
    }

    pub fn import_ecc(alg: EccAlg, private: bool, blob: &[u8]) -> Result<EccKey, String> {
        let provider = open_alg(alg.provider())?;
        let blob_type = if private { "ECCPRIVATEBLOB" } else { "ECCPUBLICBLOB" };
        let mut h_key: *mut c_void = ptr::null_mut();
        let mut input = blob.to_vec();
        let st = unsafe {
            BCryptImportKeyPair(
                provider.0,
                ptr::null_mut(),
                wide(blob_type).as_ptr(),
                &mut h_key,
                input.as_mut_ptr(),
                input.len() as u32,
                0,
            )
        };
        if st < 0 || h_key.is_null() {
            return Err(nt_err("BCryptImportKeyPair", st));
        }
        Ok(EccKey { alg, handle: h_key })
    }

    pub fn ecdh_shared(priv_key: &EccKey, peer_pub_blob: &[u8]) -> Result<[u8; 32], String> {
        if priv_key.alg != EccAlg::EcdhP256 {
            return Err("not an ECDH key".to_string());
        }
        let provider = open_alg("ECDH_P256")?;
        let mut h_pub: *mut c_void = ptr::null_mut();
        let mut input = peer_pub_blob.to_vec();
        let st = unsafe {
            BCryptImportKeyPair(
                provider.0,
                ptr::null_mut(),
                wide("ECCPUBLICBLOB").as_ptr(),
                &mut h_pub,
                input.as_mut_ptr(),
                input.len() as u32,
                0,
            )
        };
        if st < 0 || h_pub.is_null() {
            return Err(nt_err("BCryptImportKeyPair(peer)", st));
        }
        let mut h_secret: *mut c_void = ptr::null_mut();
        let st = unsafe { BCryptSecretAgreement(priv_key.handle, h_pub, &mut h_secret, 0) };
        unsafe {
            BCryptDestroyKey(h_pub);
        }
        if st < 0 || h_secret.is_null() {
            return Err(nt_err("BCryptSecretAgreement", st));
        }
        let mut buf = [0u8; 64];
        let mut written: u32 = 0;
        let st = unsafe {
            BCryptDeriveKey(
                h_secret,
                wide("TRUNCATE").as_ptr(),
                ptr::null_mut(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut written,
                0,
            )
        };
        unsafe {
            BCryptDestroySecret(h_secret);
        }
        if st < 0 {
            return Err(nt_err("BCryptDeriveKey", st));
        }
        if written < 32 {
            return Err(format!("unexpected ECDH secret length {written}"));
        }
        let mut out = [0u8; 32];
        out.copy_from_slice(&buf[..32]);
        Ok(out)
    }

    pub fn ecdsa_sign_hash(key: &EccKey, hash: &[u8; 32]) -> Result<Vec<u8>, String> {
        if key.alg != EccAlg::EcdsaP256 {
            return Err("not an ECDSA key".to_string());
        }
        let mut hash_copy = *hash;
        let mut sig = vec![0u8; 64];
        let mut written: u32 = 0;
        let st = unsafe {
            BCryptSignHash(
                key.handle,
                ptr::null_mut(),
                hash_copy.as_mut_ptr(),
                32,
                sig.as_mut_ptr(),
                sig.len() as u32,
                &mut written,
                0,
            )
        };
        if st < 0 {
            return Err(nt_err("BCryptSignHash", st));
        }
        sig.truncate(written as usize);
        Ok(sig)
    }

    pub fn ecdsa_verify_hash(pub_blob: &[u8], hash: &[u8; 32], sig: &[u8]) -> bool {
        let Ok(provider) = open_alg("ECDSA_P256") else {
            return false;
        };
        let mut h_pub: *mut c_void = ptr::null_mut();
        let mut input = pub_blob.to_vec();
        let st = unsafe {
            BCryptImportKeyPair(
                provider.0,
                ptr::null_mut(),
                wide("ECCPUBLICBLOB").as_ptr(),
                &mut h_pub,
                input.as_mut_ptr(),
                input.len() as u32,
                0,
            )
        };
        if st < 0 || h_pub.is_null() {
            return false;
        }
        let mut hash_copy = *hash;
        let mut sig_copy = sig.to_vec();
        let st = unsafe {
            BCryptVerifySignature(
                h_pub,
                ptr::null_mut(),
                hash_copy.as_mut_ptr(),
                32,
                sig_copy.as_mut_ptr(),
                sig_copy.len() as u32,
                0,
            )
        };
        unsafe {
            BCryptDestroyKey(h_pub);
        }
        st >= 0
    }

    /* ---------- AES-256-GCM ---------- */

    fn aes_provider() -> Result<Alg, String> {
        let alg = open_alg("AES")?;
        // BCRYPT_CHAINING_MODE = "ChainingMode"; BCRYPT_CHAIN_MODE_GCM = "ChainingModeGCM"
        let prop = wide("ChainingMode");
        let value = wide("ChainingModeGCM");
        let value_bytes = (value.len() * 2) as u32;
        let mut value_vec = value;
        let st = unsafe {
            BCryptSetProperty(
                alg.0,
                prop.as_ptr(),
                value_vec.as_mut_ptr() as *mut u8,
                value_bytes,
                0,
            )
        };
        if st < 0 {
            return Err(nt_err("BCryptSetProperty(GCM)", st));
        }
        Ok(alg)
    }

    fn aes_key(alg: &Alg, key: &[u8; 32]) -> Result<*mut c_void, String> {
        let mut h_key: *mut c_void = ptr::null_mut();
        let mut secret = *key;
        let st = unsafe {
            BCryptGenerateSymmetricKey(
                alg.0,
                &mut h_key,
                ptr::null_mut(),
                0,
                secret.as_mut_ptr(),
                32,
                0,
            )
        };
        if st < 0 || h_key.is_null() {
            return Err(nt_err("BCryptGenerateSymmetricKey", st));
        }
        Ok(h_key)
    }

    fn make_info<'a>(
        nonce: &'a mut [u8; 12],
        aad: &'a mut [u8],
        tag: &'a mut [u8; 16],
    ) -> BcryptAuthCipherInfo {
        BcryptAuthCipherInfo {
            cb_size: std::mem::size_of::<BcryptAuthCipherInfo>() as u32,
            info_version: 1,
            nonce: nonce.as_mut_ptr(),
            nonce_len: 12,
            auth_data: if aad.is_empty() { ptr::null_mut() } else { aad.as_mut_ptr() },
            auth_data_len: aad.len() as u32,
            tag: tag.as_mut_ptr(),
            tag_len: 16,
            mac_context: ptr::null_mut(),
            mac_context_len: 0,
            aad: 0,
            data_len: 0,
            flags: 0,
        }
    }

    pub fn aes_gcm_seal(
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<(Vec<u8>, [u8; 16]), String> {
        let alg = aes_provider()?;
        let h_key = aes_key(&alg, key)?;
        let mut nonce_copy = *nonce;
        let mut aad_copy = aad.to_vec();
        let mut tag = [0u8; 16];
        let mut info = make_info(&mut nonce_copy, &mut aad_copy, &mut tag);
        let mut out = vec![0u8; plaintext.len()];
        let mut input = plaintext.to_vec();
        let mut written: u32 = 0;
        let st = unsafe {
            BCryptEncrypt(
                h_key,
                input.as_mut_ptr(),
                input.len() as u32,
                &mut info as *mut _ as *mut c_void,
                ptr::null_mut(),
                0,
                out.as_mut_ptr(),
                out.len() as u32,
                &mut written,
                0,
            )
        };
        unsafe {
            BCryptDestroyKey(h_key);
        }
        if st < 0 {
            return Err(nt_err("BCryptEncrypt", st));
        }
        out.truncate(written as usize);
        Ok((out, tag))
    }

    pub fn aes_gcm_open(
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        ciphertext: &[u8],
        tag: &[u8; 16],
    ) -> Result<Vec<u8>, String> {
        let alg = aes_provider()?;
        let h_key = aes_key(&alg, key)?;
        let mut nonce_copy = *nonce;
        let mut aad_copy = aad.to_vec();
        let mut tag_copy = *tag;
        let mut info = make_info(&mut nonce_copy, &mut aad_copy, &mut tag_copy);
        let mut out = vec![0u8; ciphertext.len()];
        let mut input = ciphertext.to_vec();
        let mut written: u32 = 0;
        let st = unsafe {
            BCryptDecrypt(
                h_key,
                input.as_mut_ptr(),
                input.len() as u32,
                &mut info as *mut _ as *mut c_void,
                ptr::null_mut(),
                0,
                out.as_mut_ptr(),
                out.len() as u32,
                &mut written,
                0,
            )
        };
        unsafe {
            BCryptDestroyKey(h_key);
        }
        if st < 0 {
            // STATUS_AUTH_TAG_MISMATCH 等：认证失败，不返回任何明文
            return Err("authenticated decryption failed".to_string());
        }
        out.truncate(written as usize);
        Ok(out)
    }

    /* ---------- DPAPI ---------- */

    pub fn dpapi_protect(plain: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
        let in_blob = DataBlob {
            cb_data: plain.len() as u32,
            pb_data: plain.as_ptr() as *mut u8,
        };
        let ent_blob = DataBlob {
            cb_data: entropy.len() as u32,
            pb_data: entropy.as_ptr() as *mut u8,
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                ptr::null(),
                if entropy.is_empty() { ptr::null() } else { &ent_blob },
                ptr::null_mut(),
                ptr::null_mut(),
                0x1, // CRYPTPROTECT_UI_FORBIDDEN
                &mut out_blob,
            )
        };
        if ok == 0 {
            return Err("CryptProtectData failed".to_string());
        }
        let data = unsafe {
            let slice = std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize);
            let v = slice.to_vec();
            LocalFree(out_blob.pb_data as *mut c_void);
            v
        };
        Ok(data)
    }

    pub fn dpapi_unprotect(cipher: &[u8], entropy: &[u8]) -> Result<Vec<u8>, String> {
        let in_blob = DataBlob {
            cb_data: cipher.len() as u32,
            pb_data: cipher.as_ptr() as *mut u8,
        };
        let ent_blob = DataBlob {
            cb_data: entropy.len() as u32,
            pb_data: entropy.as_ptr() as *mut u8,
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                ptr::null_mut(),
                if entropy.is_empty() { ptr::null() } else { &ent_blob },
                ptr::null_mut(),
                ptr::null_mut(),
                0x1,
                &mut out_blob,
            )
        };
        if ok == 0 {
            return Err("CryptUnprotectData failed（密钥文件可能来自其它 Windows 账户或已损坏）".to_string());
        }
        let data = unsafe {
            let slice = std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize);
            let v = slice.to_vec();
            LocalFree(out_blob.pb_data as *mut c_void);
            v
        };
        Ok(data)
    }
}

#[cfg(windows)]
pub use win::{
    aes_gcm_open, aes_gcm_seal, dpapi_protect, dpapi_unprotect, ecdh_shared, ecdsa_sign_hash,
    ecdsa_verify_hash, export_ecc, generate_ecc, import_ecc, random_bytes, EccAlg, EccKey,
};

#[cfg(not(windows))]
mod fallback {
    pub fn random_bytes(_len: usize) -> Result<Vec<u8>, String> {
        Err("pure-private edition requires Windows CNG".to_string())
    }
    pub fn dpapi_protect(_plain: &[u8], _entropy: &[u8]) -> Result<Vec<u8>, String> {
        Err("DPAPI is only available on Windows".to_string())
    }
    pub fn dpapi_unprotect(_cipher: &[u8], _entropy: &[u8]) -> Result<Vec<u8>, String> {
        Err("DPAPI is only available on Windows".to_string())
    }
}

#[cfg(not(windows))]
pub use fallback::{dpapi_protect, dpapi_unprotect, random_bytes};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc4231_case_2() {
        // RFC 4231 Test Case 2
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_encode(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn hkdf_sha256_matches_rfc5869_case_1() {
        let ikm = hex_decode("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b").unwrap();
        let salt = hex_decode("000102030405060708090a0b0c").unwrap();
        let info = hex_decode("f0f1f2f3f4f5f6f7f8f9").unwrap();
        let okm = hkdf_sha256(&ikm, &salt, &info, 42);
        assert_eq!(
            hex_encode(&okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );
    }

    #[test]
    fn pbkdf2_hmac_sha256_matches_rfc6070_style_vector() {
        // 标准测试向量：PBKDF2-HMAC-SHA256, P="password", S="salt", c=1/2, dkLen=32
        let one = pbkdf2_hmac_sha256(b"password", b"salt", 1, 32);
        assert_eq!(
            hex_encode(&one),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        let two = pbkdf2_hmac_sha256(b"password", b"salt", 2, 32);
        assert_eq!(
            hex_encode(&two),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
    }

    #[test]
    fn hex_roundtrip_and_ct_eq() {
        let raw = vec![0x00, 0x0f, 0xa5, 0xff, 0x10];
        let hex = hex_encode(&raw);
        assert_eq!(hex, "000fa5ff10");
        assert_eq!(hex_decode(&hex).unwrap(), raw);
        assert!(hex_decode("zz").is_err());
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    #[cfg(windows)]
    #[test]
    fn cng_random_ecdh_ecdsa_and_aes_gcm_roundtrip() {
        let r1 = random_bytes(32).unwrap();
        let r2 = random_bytes(32).unwrap();
        assert_eq!(r1.len(), 32);
        assert_ne!(r1, r2);

        // ECDH：双方各自生成密钥，导出的共享密钥必须一致
        let a = generate_ecc(EccAlg::EcdhP256).unwrap();
        let b = generate_ecc(EccAlg::EcdhP256).unwrap();
        let a_pub = export_ecc(&a, false).unwrap();
        let b_pub = export_ecc(&b, false).unwrap();
        assert_eq!(a_pub.len(), 72);
        assert_eq!(b_pub.len(), 72);
        let s1 = ecdh_shared(&a, &b_pub).unwrap();
        let s2 = ecdh_shared(&b, &a_pub).unwrap();
        assert_eq!(s1, s2);

        // ECDSA：签名可通过，篡改后失败
        let signer = generate_ecc(EccAlg::EcdsaP256).unwrap();
        let pub_blob = export_ecc(&signer, false).unwrap();
        let priv_blob = export_ecc(&signer, true).unwrap();
        let imported = import_ecc(EccAlg::EcdsaP256, true, &priv_blob).unwrap();
        let msg_hash = sha256(b"hello private edition");
        let sig = ecdsa_sign_hash(&imported, &msg_hash).unwrap();
        assert_eq!(sig.len(), 64);
        assert!(ecdsa_verify_hash(&pub_blob, &msg_hash, &sig));
        let mut bad_hash = msg_hash;
        bad_hash[0] ^= 1;
        assert!(!ecdsa_verify_hash(&pub_blob, &bad_hash, &sig));

        // AES-256-GCM：加解密往返；篡改密文 / AAD / 标签均失败
        let key = random_bytes(32).unwrap();
        let mut key_arr = [0u8; 32];
        key_arr.copy_from_slice(&key);
        let nonce = [7u8; 12];
        let aad = b"seq=1";
        let plain = b"secret message for e2e channel";
        let (ct, tag) = aes_gcm_seal(&key_arr, &nonce, aad, plain).unwrap();
        assert_eq!(ct.len(), plain.len());
        let opened = aes_gcm_open(&key_arr, &nonce, aad, &ct, &tag).unwrap();
        assert_eq!(opened, plain);
        let mut bad_tag = tag;
        bad_tag[0] ^= 1;
        assert!(aes_gcm_open(&key_arr, &nonce, aad, &ct, &bad_tag).is_err());
        assert!(aes_gcm_open(&key_arr, &nonce, b"seq=2", &ct, &tag).is_err());
        let mut bad_ct = ct.clone();
        bad_ct[0] ^= 1;
        assert!(aes_gcm_open(&key_arr, &nonce, aad, &bad_ct, &tag).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_protect_unprotect_roundtrip() {
        let plain = b"device private key material";
        let entropy = b"landrop-pro-test";
        let enc = dpapi_protect(plain, entropy).unwrap();
        assert_ne!(enc, plain);
        let dec = dpapi_unprotect(&enc, entropy).unwrap();
        assert_eq!(dec, plain);
        assert!(dpapi_unprotect(&enc, b"wrong-entropy").is_err());
    }
}
