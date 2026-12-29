use std::{
    io::{self, IoSliceMut},
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll},
    time::Duration,
};

pub static MSE_INIT_OK: AtomicU64 = AtomicU64::new(0);
pub static MSE_INIT_FAIL: AtomicU64 = AtomicU64::new(0);
pub static MSE_INIT_RC4: AtomicU64 = AtomicU64::new(0);
pub static MSE_INIT_PLAIN: AtomicU64 = AtomicU64::new(0);

pub fn mse_counters() -> (u64, u64, u64, u64) {
    (
        MSE_INIT_OK.load(Ordering::Relaxed),
        MSE_INIT_FAIL.load(Ordering::Relaxed),
        MSE_INIT_RC4.load(Ordering::Relaxed),
        MSE_INIT_PLAIN.load(Ordering::Relaxed),
    )
}

use anyhow::{Context as _, bail};
use librqbit_core::Id20;
use rand::RngExt;
use sha1w::{ISha1, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::{
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite},
    vectored_traits::AsyncReadVectored,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncryptionMode {
    Disable,
    Prefer,
    Require,
}

impl Default for EncryptionMode {
    fn default() -> Self {
        Self::Prefer
    }
}

// Standard 768-bit prime P from BitTorrent MSE/PE specification (big-endian, 96 bytes)
const P_BYTES: [u8; 96] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xC9, 0x0F, 0xDA, 0xA2, 0x21, 0x68, 0xC2, 0x34,
    0xC4, 0xC6, 0x62, 0x8B, 0x80, 0xDC, 0x1C, 0xD1, 0x29, 0x02, 0x4E, 0x08, 0x8A, 0x67, 0xCC, 0x74,
    0x02, 0x0B, 0xBE, 0xA6, 0x3B, 0x13, 0x9B, 0x22, 0x51, 0x4A, 0x08, 0x79, 0x8E, 0x34, 0x04, 0xDD,
    0xEF, 0x95, 0x19, 0xB3, 0xCD, 0x3A, 0x43, 0x1B, 0x30, 0x2B, 0x0A, 0x6D, 0xF2, 0x5F, 0x14, 0x37,
    0x4F, 0xE1, 0x35, 0x6D, 0x6D, 0x51, 0xC2, 0x45, 0xE4, 0x85, 0xB5, 0x76, 0x62, 0x5E, 0x7E, 0xC6,
    0xF4, 0x4C, 0x42, 0xE9, 0xA6, 0x3A, 0x36, 0x21, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x05, 0x63,
];

type U768 = [u64; 12]; // little-endian limbs

const fn from_be_96(b: &[u8; 96]) -> U768 {
    let mut out = [0u64; 12];
    let mut i = 0;
    while i < 12 {
        let off = (11 - i) * 8;
        out[i] = u64::from_be_bytes([
            b[off],
            b[off + 1],
            b[off + 2],
            b[off + 3],
            b[off + 4],
            b[off + 5],
            b[off + 6],
            b[off + 7],
        ]);
        i += 1;
    }
    out
}

fn to_be_96(v: &U768) -> [u8; 96] {
    let mut out = [0u8; 96];
    for i in 0..12 {
        let off = (11 - i) * 8;
        out[off..off + 8].copy_from_slice(&v[i].to_be_bytes());
    }
    out
}

const fn ge_768(a: &U768, b: &U768) -> bool {
    let mut i = 12;
    while i > 0 {
        i -= 1;
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

const fn sub_768(a: &mut U768, b: &U768) {
    let mut borrow = 0u128;
    let mut i = 0;
    while i < 12 {
        let diff = (a[i] as u128).wrapping_sub(b[i] as u128).wrapping_sub(borrow);
        a[i] = diff as u64;
        borrow = (diff >> 127) & 1;
        i += 1;
    }
}

const fn add_mod_const(a: &U768, b: &U768, m: &U768) -> U768 {
    let mut res = [0u64; 12];
    let mut carry = 0u128;
    let mut i = 0;
    while i < 12 {
        let sum = (a[i] as u128) + (b[i] as u128) + carry;
        res[i] = sum as u64;
        carry = sum >> 64;
        i += 1;
    }
    if carry != 0 || ge_768(&res, m) {
        sub_768(&mut res, m);
    }
    res
}

/// Compute -m[0]^{-1} mod 2^64 using Newton's method.
const fn mont_n0_inv(m0: u64) -> u64 {
    let mut inv = 1u64;
    let mut i = 0;
    while i < 6 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(m0.wrapping_mul(inv)));
        i += 1;
    }
    inv.wrapping_neg()
}

/// Compute R^2 mod m where R = 2^768.
const fn compute_r2(m: &U768) -> U768 {
    // R mod m = 2^768 - m (since m has top bit set, m < 2^768 < 2m)
    let mut r = [0u64; 12];
    let mut borrow = 0u128;
    let mut i = 0;
    while i < 12 {
        let diff = 0u128.wrapping_sub(m[i] as u128).wrapping_sub(borrow);
        r[i] = diff as u64;
        borrow = (diff >> 127) & 1;
        i += 1;
    }
    // Double 768 times mod m to get R^2 mod m
    let mut acc = r;
    let mut step = 0;
    while step < 768 {
        acc = add_mod_const(&acc, &acc, m);
        step += 1;
    }
    acc
}

const P_LIMBS: U768 = from_be_96(&P_BYTES);
const P_N0_INV: u64 = mont_n0_inv(P_LIMBS[0]);
const P_R2: U768 = compute_r2(&P_LIMBS);
const P_R: U768 = {
    let mut r = [0u64; 12];
    let mut borrow = 0u128;
    let mut i = 0;
    while i < 12 {
        let diff = 0u128.wrapping_sub(P_LIMBS[i] as u128).wrapping_sub(borrow);
        r[i] = diff as u64;
        borrow = (diff >> 127) & 1;
        i += 1;
    }
    r
};

/// CIOS Montgomery multiplication: returns (a * b * R^{-1}) mod P_LIMBS.
#[inline]
fn mont_mul(a: &U768, b: &U768) -> U768 {
    let mut t = [0u64; 14];
    for i in 0..12 {
        let ai = a[i] as u128;
        let mut carry = 0u128;
        for j in 0..12 {
            let sum = (t[j] as u128) + ai * (b[j] as u128) + carry;
            t[j] = sum as u64;
            carry = sum >> 64;
        }
        let sum = (t[12] as u128) + carry;
        t[12] = sum as u64;
        t[13] = (sum >> 64) as u64;

        let u = t[0].wrapping_mul(P_N0_INV) as u128;
        let sum = (t[0] as u128) + u * (P_LIMBS[0] as u128);
        let mut carry = sum >> 64;
        for j in 1..12 {
            let sum = (t[j] as u128) + u * (P_LIMBS[j] as u128) + carry;
            t[j - 1] = sum as u64;
            carry = sum >> 64;
        }
        let sum = (t[12] as u128) + carry;
        t[11] = sum as u64;
        let sum2 = (t[13] as u128) + (sum >> 64);
        t[12] = sum2 as u64;
        t[13] = 0;
    }

    let mut res = [0u64; 12];
    res.copy_from_slice(&t[..12]);
    if t[12] != 0 || ge_768(&res, &P_LIMBS) {
        sub_768(&mut res, &P_LIMBS);
    }
    res
}

fn pow_mod_be(base_be: &[u8; 96], exp: &[u8; 20]) -> [u8; 96] {
    let mut base = from_be_96(base_be);
    if ge_768(&base, &P_LIMBS) {
        sub_768(&mut base, &P_LIMBS);
    }
    let base_m = mont_mul(&base, &P_R2);
    let mut res_m = P_R; // 1 in Montgomery form
    for &byte in exp {
        for bit in (0..8).rev() {
            res_m = mont_mul(&res_m, &res_m);
            if ((byte >> bit) & 1) != 0 {
                res_m = mont_mul(&res_m, &base_m);
            }
        }
    }
    let one = {
        let mut o = [0u64; 12];
        o[0] = 1;
        o
    };
    let res = mont_mul(&res_m, &one);
    to_be_96(&res)
}

fn dh_pubkey(priv_exp: &[u8; 20]) -> [u8; 96] {
    let mut g = [0u8; 96];
    g[95] = 2;
    pow_mod_be(&g, priv_exp)
}

struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    fn new(key: &[u8]) -> Self {
        let mut s = [0u8; 256];
        for (idx, v) in s.iter_mut().enumerate() {
            *v = idx as u8;
        }
        let mut j: u8 = 0;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, j as usize);
        }
        let mut rc4 = Self { s, i: 0, j: 0 };
        let mut discard = [0u8; 1024];
        rc4.apply(&mut discard);
        rc4
    }

    #[inline]
    fn apply(&mut self, data: &mut [u8]) {
        let mut i = self.i;
        let mut j = self.j;
        let s = &mut self.s;
        for b in data.iter_mut() {
            i = i.wrapping_add(1);
            let si = s[i as usize];
            j = j.wrapping_add(si);
            let sj = s[j as usize];
            s[i as usize] = sj;
            s[j as usize] = si;
            let k = s[si.wrapping_add(sj) as usize];
            *b ^= k;
        }
        self.i = i;
        self.j = j;
    }
}

fn sha1_parts(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = Sha1::new();
    for p in parts {
        h.update(p);
    }
    h.finish()
}

struct PrefixedReader {
    prefix: Vec<u8>,
    pos: usize,
    inner: BoxAsyncReadVectored,
}

impl AsyncRead for PrefixedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let rem = &self.prefix[self.pos..];
            let n = rem.len().min(buf.remaining());
            buf.put_slice(&rem[..n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncReadVectored for PrefixedReader {
    fn poll_read_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        vec: &mut [IoSliceMut<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.pos < self.prefix.len() {
            let mut total = 0;
            for slice in vec.iter_mut() {
                if self.pos >= self.prefix.len() {
                    break;
                }
                let rem = &self.prefix[self.pos..];
                let n = rem.len().min(slice.len());
                slice[..n].copy_from_slice(&rem[..n]);
                self.pos += n;
                total += n;
            }
            return Poll::Ready(Ok(total));
        }
        Pin::new(&mut self.inner).poll_read_vectored(cx, vec)
    }
}

struct MseReader {
    prefix: Vec<u8>,
    pos: usize,
    inner: BoxAsyncReadVectored,
    rc4: Rc4,
}

impl AsyncRead for MseReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let rem = &self.prefix[self.pos..];
            let n = rem.len().min(buf.remaining());
            buf.put_slice(&rem[..n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let after = buf.filled().len();
                if after > before {
                    let slice = &mut buf.filled_mut()[before..after];
                    self.rc4.apply(slice);
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl AsyncReadVectored for MseReader {
    fn poll_read_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        vec: &mut [IoSliceMut<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.pos < self.prefix.len() {
            let mut total = 0;
            for slice in vec.iter_mut() {
                if self.pos >= self.prefix.len() {
                    break;
                }
                let rem = &self.prefix[self.pos..];
                let n = rem.len().min(slice.len());
                slice[..n].copy_from_slice(&rem[..n]);
                self.pos += n;
                total += n;
            }
            return Poll::Ready(Ok(total));
        }
        match Pin::new(&mut self.inner).poll_read_vectored(cx, vec) {
            Poll::Ready(Ok(n)) => {
                let mut left = n;
                for slice in vec.iter_mut() {
                    if left == 0 {
                        break;
                    }
                    let take = left.min(slice.len());
                    self.rc4.apply(&mut slice[..take]);
                    left -= take;
                }
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }
}

struct MseWriter {
    inner: BoxAsyncWrite,
    rc4: Rc4,
    scratch: Vec<u8>,
    scratch_pos: usize,
    pending_return_len: usize,
}

impl AsyncWrite for MseWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if this.pending_return_len == 0 {
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            this.scratch.clear();
            this.scratch.extend_from_slice(buf);
            this.rc4.apply(&mut this.scratch);
            this.scratch_pos = 0;
            this.pending_return_len = buf.len();
        }
        while this.scratch_pos < this.scratch.len() {
            match Pin::new(&mut this.inner).poll_write(cx, &this.scratch[this.scratch_pos..]) {
                Poll::Ready(Ok(0)) => {
                    this.scratch.clear();
                    this.scratch_pos = 0;
                    this.pending_return_len = 0;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "MSE write zero",
                    )));
                }
                Poll::Ready(Ok(n)) => {
                    this.scratch_pos += n;
                }
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => {
                    this.scratch.clear();
                    this.scratch_pos = 0;
                    this.pending_return_len = 0;
                    return Poll::Ready(Err(e));
                }
            }
        }
        let ret = this.pending_return_len;
        this.scratch.clear();
        this.scratch_pos = 0;
        this.pending_return_len = 0;
        Poll::Ready(Ok(ret))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        while this.scratch_pos < this.scratch.len() {
            match Pin::new(&mut this.inner).poll_write(cx, &this.scratch[this.scratch_pos..]) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "MSE write zero during flush",
                    )));
                }
                Poll::Ready(Ok(n)) => this.scratch_pos += n,
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            }
        }
        this.scratch.clear();
        this.scratch_pos = 0;
        this.pending_return_len = 0;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.as_mut().poll_flush(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut self.inner).poll_shutdown(cx),
            other => other,
        }
    }
}

/// Buffered reader used during MSE handshake so sync_to_marker reads in chunks
/// without losing any bytes that arrive right after the sync marker.
struct HandshakeBufReader {
    inner: BoxAsyncReadVectored,
    buf: Vec<u8>,
    pos: usize,
}

impl HandshakeBufReader {
    fn new(inner: BoxAsyncReadVectored) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(1024),
            pos: 0,
        }
    }

    async fn read_more(&mut self) -> anyhow::Result<usize> {
        let mut tmp = [0u8; 512];
        let n = self.inner.read(&mut tmp).await?;
        if n == 0 {
            bail!("MSE unexpected EOF");
        }
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(n)
    }

    async fn read_exact(&mut self, out: &mut [u8]) -> anyhow::Result<()> {
        let mut filled = 0;
        while filled < out.len() {
            let avail = self.buf.len() - self.pos;
            if avail > 0 {
                let take = avail.min(out.len() - filled);
                out[filled..filled + take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
                self.pos += take;
                filled += take;
            } else {
                self.read_more().await?;
            }
        }
        Ok(())
    }

    async fn sync_to_marker(&mut self, marker: &[u8], max_pad: usize) -> anyhow::Result<()> {
        let mlen = marker.len();
        let max_total = max_pad + mlen;
        let mut scanned = 0usize;
        let mut search_from = 0usize;
        loop {
            let avail = &self.buf[self.pos..];
            if avail.len() >= mlen {
                let limit = avail.len().min(max_total.saturating_sub(scanned));
                if limit >= mlen {
                    let start = search_from.min(limit - mlen);
                    for i in start..=(limit - mlen) {
                        if &avail[i..i + mlen] == marker {
                            self.pos += i + mlen;
                            return Ok(());
                        }
                    }
                    search_from = limit.saturating_sub(mlen - 1);
                }
            }
            if scanned + (self.buf.len() - self.pos) >= max_total {
                bail!("MSE sync marker not found within {} bytes", max_pad);
            }
            // Keep only the last mlen-1 bytes if buffer grows past max_total
            let cur_len = self.buf.len() - self.pos;
            if cur_len >= mlen {
                let drop_n = cur_len - (mlen - 1);
                self.pos += drop_n;
                scanned += drop_n;
                search_from = 0;
            }
            self.read_more().await?;
        }
    }

    fn into_parts(self) -> (BoxAsyncReadVectored, Vec<u8>) {
        let rem = self.buf[self.pos..].to_vec();
        (self.inner, rem)
    }
}

pub(crate) async fn initiator_handshake(
    reader: BoxAsyncReadVectored,
    mut writer: BoxAsyncWrite,
    info_hash: Id20,
    mode: EncryptionMode,
    timeout_dur: Duration,
) -> anyhow::Result<(BoxAsyncReadVectored, BoxAsyncWrite)> {
    tokio::time::timeout(timeout_dur, async move {
        let mut hr = HandshakeBufReader::new(reader);

        let mut priv_x = [0u8; 20];
        let pad_len: usize;
        let mut pad_a = [0u8; 64];
        {
            let mut rng = rand::rng();
            rng.fill(&mut priv_x);
            pad_len = (rng.random::<u32>() as usize) % 64;
            rng.fill(&mut pad_a[..pad_len]);
        }

        // Step 1: send Ya || PadA
        let pub_ya = dh_pubkey(&priv_x);
        let mut out = Vec::with_capacity(96 + pad_len);
        out.extend_from_slice(&pub_ya);
        out.extend_from_slice(&pad_a[..pad_len]);
        writer.write_all(&out).await?;
        writer.flush().await?;

        // Step 2: receive Yb (PadB follows and is skipped during Step 4 sync)
        let mut pub_yb = [0u8; 96];
        hr.read_exact(&mut pub_yb).await?;

        let s = pow_mod_be(&pub_yb, &priv_x);
        let ih = info_hash.0;

        let req1 = sha1_parts(&[b"req1", &s]);
        let req2 = sha1_parts(&[b"req2", &ih]);
        let req3 = sha1_parts(&[b"req3", &s]);
        let mut xor_hash = [0u8; 20];
        for i in 0..20 {
            xor_hash[i] = req2[i] ^ req3[i];
        }

        let mut enc = Rc4::new(&sha1_parts(&[b"keyA", &s, &ih]));
        let mut dec = Rc4::new(&sha1_parts(&[b"keyB", &s, &ih]));

        // Step 3: send req1 || xor_hash || ENCRYPT(VC || crypto_provide || len(PadC) || PadC || len(IA))
        let mut step3 = Vec::with_capacity(40 + 16);
        step3.extend_from_slice(&req1);
        step3.extend_from_slice(&xor_hash);
        let mut enc_part = [0u8; 16];
        // VC = 8 zero bytes [0..8]
        // crypto_provide [8..12]: 0x02 = RC4, 0x03 = Plaintext | RC4
        enc_part[11] = if mode == EncryptionMode::Require {
            0x02
        } else {
            0x03
        };
        // len(PadC) = 0 [12..14], len(IA) = 0 [14..16]
        enc.apply(&mut enc_part);
        step3.extend_from_slice(&enc_part);
        writer.write_all(&step3).await?;
        writer.flush().await?;

        // Step 4 (per BitTorrent MSE/PE spec):
        // Responder sends: PadB (0..512 bytes) || ENCRYPT_B(VC || crypto_select || len(PadD) || PadD)
        // Compute ENCRYPT_B(VC) (advancing `dec` by 8 bytes) and sync to it across PadB.
        let mut expected_vc = [0u8; 8];
        dec.apply(&mut expected_vc);
        hr.sync_to_marker(&expected_vc, 512).await?;

        let mut hdr = [0u8; 6];
        hr.read_exact(&mut hdr).await?;
        dec.apply(&mut hdr);

        let crypto_select = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
        let pad_d_len = u16::from_be_bytes(hdr[4..6].try_into().unwrap()) as usize;
        if pad_d_len > 512 {
            bail!("MSE PadD too large: {pad_d_len}");
        }
        if pad_d_len > 0 {
            let mut pad_d = vec![0u8; pad_d_len];
            hr.read_exact(&mut pad_d).await?;
            dec.apply(&mut pad_d);
        }

        let (inner_reader, mut leftover) = hr.into_parts();

        if (crypto_select & 0x02) != 0 {
            MSE_INIT_RC4.fetch_add(1, Ordering::Relaxed);
            // RC4 full stream encryption
            if !leftover.is_empty() {
                dec.apply(&mut leftover);
            }
            Ok((
                Box::new(MseReader {
                    prefix: leftover,
                    pos: 0,
                    inner: inner_reader,
                    rc4: dec,
                }) as BoxAsyncReadVectored,
                Box::new(MseWriter {
                    inner: writer,
                    rc4: enc,
                    scratch: Vec::new(),
                    scratch_pos: 0,
                    pending_return_len: 0,
                }) as BoxAsyncWrite,
            ))
        } else if (crypto_select & 0x01) != 0 && mode != EncryptionMode::Require {
            MSE_INIT_PLAIN.fetch_add(1, Ordering::Relaxed);
            // Plaintext selected after encrypted handshake
            Ok((
                Box::new(PrefixedReader {
                    prefix: leftover,
                    pos: 0,
                    inner: inner_reader,
                }) as BoxAsyncReadVectored,
                writer,
            ))
        } else {
            bail!("MSE responder selected unsupported crypto={crypto_select:#x}");
        }
    })
    .await
    .context("MSE initiator handshake timeout")?
}

pub(crate) async fn responder_handshake(
    reader: BoxAsyncReadVectored,
    mut writer: BoxAsyncWrite,
    known_hashes: &[Id20],
    mode: EncryptionMode,
    timeout_dur: Duration,
) -> anyhow::Result<(BoxAsyncReadVectored, BoxAsyncWrite)> {
    tokio::time::timeout(timeout_dur, async move {
        let mut hr = HandshakeBufReader::new(reader);

        let mut first20 = [0u8; 20];
        hr.read_exact(&mut first20).await?;

        if &first20 == b"\x13BitTorrent protocol" {
            if mode == EncryptionMode::Require {
                bail!("Incoming plaintext connection rejected (encryption required)");
            }
            let (inner_reader, leftover) = hr.into_parts();
            let mut prefix = Vec::with_capacity(20 + leftover.len());
            prefix.extend_from_slice(&first20);
            prefix.extend_from_slice(&leftover);
            return Ok((
                Box::new(PrefixedReader {
                    prefix,
                    pos: 0,
                    inner: inner_reader,
                }) as BoxAsyncReadVectored,
                writer,
            ));
        }

        if mode == EncryptionMode::Disable {
            bail!("Incoming encrypted connection rejected (encryption disabled)");
        }

        // Step 1: finish reading Ya (96 bytes total)
        let mut pub_ya = [0u8; 96];
        pub_ya[..20].copy_from_slice(&first20);
        hr.read_exact(&mut pub_ya[20..]).await?;

        // Step 2: send Yb (PadB = 0 bytes)
        let mut priv_y = [0u8; 20];
        rand::rng().fill(&mut priv_y);
        let pub_yb = dh_pubkey(&priv_y);
        writer.write_all(&pub_yb).await?;
        writer.flush().await?;

        // Step 3: compute S, sync across PadA to HASH("req1", S)
        let s = pow_mod_be(&pub_ya, &priv_y);
        let req1 = sha1_parts(&[b"req1", &s]);
        hr.sync_to_marker(&req1, 512).await?;

        let mut xor_hash = [0u8; 20];
        hr.read_exact(&mut xor_hash).await?;
        let req3 = sha1_parts(&[b"req3", &s]);
        let mut target_req2 = [0u8; 20];
        for i in 0..20 {
            target_req2[i] = xor_hash[i] ^ req3[i];
        }

        let matched_ih = known_hashes
            .iter()
            .find(|ih| sha1_parts(&[b"req2", &ih.0]) == target_req2)
            .copied()
            .context("MSE incoming unknown info_hash")?;

        let mut dec = Rc4::new(&sha1_parts(&[b"keyA", &s, &matched_ih.0]));
        let mut enc = Rc4::new(&sha1_parts(&[b"keyB", &s, &matched_ih.0]));

        let mut hdr = [0u8; 14];
        hr.read_exact(&mut hdr).await?;
        dec.apply(&mut hdr);
        if hdr[..8] != [0u8; 8] {
            bail!("MSE invalid VC from initiator");
        }
        let crypto_provide = u32::from_be_bytes(hdr[8..12].try_into().unwrap());
        let select_rc4 = if mode == EncryptionMode::Require {
            if (crypto_provide & 0x02) == 0 {
                bail!("MSE initiator did not provide RC4");
            }
            true
        } else if (crypto_provide & 0x01) != 0 {
            // Prefer plaintext stream after encrypted handshake to save CPU if allowed
            false
        } else if (crypto_provide & 0x02) != 0 {
            true
        } else {
            bail!("MSE initiator provided unsupported crypto={crypto_provide:#x}");
        };

        let pad_c_len = u16::from_be_bytes(hdr[12..14].try_into().unwrap()) as usize;
        if pad_c_len > 512 {
            bail!("MSE PadC too large");
        }
        if pad_c_len > 0 {
            let mut pad_c = vec![0u8; pad_c_len];
            hr.read_exact(&mut pad_c).await?;
            dec.apply(&mut pad_c);
        }

        let mut ia_len_buf = [0u8; 2];
        hr.read_exact(&mut ia_len_buf).await?;
        dec.apply(&mut ia_len_buf);
        let ia_len = u16::from_be_bytes(ia_len_buf) as usize;
        let mut ia = vec![0u8; ia_len];
        if ia_len > 0 {
            hr.read_exact(&mut ia).await?;
            dec.apply(&mut ia);
        }

        // Step 4 (per BitTorrent MSE/PE spec):
        // Send ENCRYPT_B(VC(8B) || crypto_select(4B) || len(PadD)(2B=0)) -- NO req1 prefix!
        let mut resp_enc = [0u8; 14];
        resp_enc[11] = if select_rc4 { 0x02 } else { 0x01 };
        enc.apply(&mut resp_enc);
        writer.write_all(&resp_enc).await?;
        writer.flush().await?;

        let (inner_reader, mut leftover) = hr.into_parts();

        if select_rc4 {
            if !leftover.is_empty() {
                dec.apply(&mut leftover);
            }
            ia.extend_from_slice(&leftover);
            Ok((
                Box::new(MseReader {
                    prefix: ia,
                    pos: 0,
                    inner: inner_reader,
                    rc4: dec,
                }) as BoxAsyncReadVectored,
                Box::new(MseWriter {
                    inner: writer,
                    rc4: enc,
                    scratch: Vec::new(),
                    scratch_pos: 0,
                    pending_return_len: 0,
                }) as BoxAsyncWrite,
            ))
        } else {
            ia.extend_from_slice(&leftover);
            Ok((
                Box::new(PrefixedReader {
                    prefix: ia,
                    pos: 0,
                    inner: inner_reader,
                }) as BoxAsyncReadVectored,
                writer,
            ))
        }
    })
    .await
    .context("MSE responder handshake timeout")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vectored_traits::AsyncReadVectoredIntoCompat;

    #[test]
    fn test_dh_symmetry_and_montgomery() {
        let mut priv_a = [0u8; 20];
        let mut priv_b = [0u8; 20];
        for i in 0..20 {
            priv_a[i] = (i as u8).wrapping_mul(17).wrapping_add(3);
            priv_b[i] = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        let pub_a = dh_pubkey(&priv_a);
        let pub_b = dh_pubkey(&priv_b);
        let sec_a = pow_mod_be(&pub_b, &priv_a);
        let sec_b = pow_mod_be(&pub_a, &priv_b);
        assert_eq!(sec_a, sec_b);
        assert_ne!(sec_a, [0u8; 96]);
    }

    #[tokio::test]
    async fn test_mse_handshake_rc4_roundtrip() {
        let ih = Id20::new([0x42; 20]);
        let (a_stream, b_stream) = tokio::io::duplex(4096);
        let (ar, aw) = tokio::io::split(a_stream);
        let (br, bw) = tokio::io::split(b_stream);

        let init_fut = initiator_handshake(
            Box::new(ar.into_vectored_compat()),
            Box::new(aw),
            ih,
            EncryptionMode::Require,
            Duration::from_secs(5),
        );
        let known = [ih];
        let resp_fut = responder_handshake(
            Box::new(br.into_vectored_compat()),
            Box::new(bw),
            &known,
            EncryptionMode::Require,
            Duration::from_secs(5),
        );

        let ((mut ar, mut aw), (mut br, mut bw)) = tokio::try_join!(init_fut, resp_fut).unwrap();

        aw.write_all(b"\x13BitTorrent protocol_hello").await.unwrap();
        aw.flush().await.unwrap();
        let mut buf = [0u8; 26];
        br.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"\x13BitTorrent protocol_hello");

        bw.write_all(b"reply_payload_12345").await.unwrap();
        bw.flush().await.unwrap();
        let mut buf2 = [0u8; 19];
        ar.read_exact(&mut buf2).await.unwrap();
        assert_eq!(&buf2, b"reply_payload_12345");
    }

    #[tokio::test]
    async fn test_mse_handshake_prefer_plaintext_selection() {
        let ih = Id20::new([0x77; 20]);
        let (a_stream, b_stream) = tokio::io::duplex(4096);
        let (ar, aw) = tokio::io::split(a_stream);
        let (br, bw) = tokio::io::split(b_stream);

        let init_fut = initiator_handshake(
            Box::new(ar.into_vectored_compat()),
            Box::new(aw),
            ih,
            EncryptionMode::Prefer,
            Duration::from_secs(5),
        );
        let known = [ih];
        let resp_fut = responder_handshake(
            Box::new(br.into_vectored_compat()),
            Box::new(bw),
            &known,
            EncryptionMode::Prefer,
            Duration::from_secs(5),
        );

        let ((mut ar, mut aw), (mut br, mut bw)) = tokio::try_join!(init_fut, resp_fut).unwrap();

        aw.write_all(b"ping_plain").await.unwrap();
        aw.flush().await.unwrap();
        let mut buf = [0u8; 10];
        br.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping_plain");

        bw.write_all(b"pong_plain").await.unwrap();
        bw.flush().await.unwrap();
        let mut buf2 = [0u8; 10];
        ar.read_exact(&mut buf2).await.unwrap();
        assert_eq!(&buf2, b"pong_plain");
    }
}
