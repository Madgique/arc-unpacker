//! FitGirl's `bcm` stage decoded inside arc-unpack: the decoder of BCM 1.25 by Ilya Muravyov,
//! ported exactly, with a faster inverse BWT.
//!
//! Some repacks pack archives as `4x4:b64mb:bcm` or `4x4:b256mb:bcm` (Batman: Arkham City, GTA
//! IV, Prototype, Spider-Man: Shattered Dimensions, Stardew Valley). Every 4x4 block then goes
//! through the repack's bcm.exe, BCM 1.25 built for 32-bit Windows, with a temp file on each
//! side: it decodes the block's bytes one at a time with its context model, then undoes the BWT
//! by following one chain of links through a 4n-byte table, where each step waits for memory.
//! About 10 s per 64 MB block (Batman: Arkham City's step 1 waits 188 s for it).
//!
//! Here: the same context model and arithmetic decoder, step for step, with the same checks
//! (the "BCM!" tag, each block's size and index, the CRC-32 of everything decoded) and the same
//! output. Two things are done differently, neither of which changes a byte:
//! - The inverse BWT follows the chain from many places at once. Evenly spaced values in the
//!   link table are marked while it is built, which cuts the chain into segments; `LANES` of them
//!   are walked in step, so their memory reads overlap instead of waiting one after another, and
//!   the segments are put back in chain order. A broken table (a corrupt stream) is caught: the
//!   segments must form one chain of exactly the block's length.
//! - The byte each step outputs is read off the bucket its link sits in (the sorted column),
//!   from a 1 KB table, instead of from the block: one random read per step instead of two.
//!
//! The stage takes over only from FitGirl's bcm.exe (by SHA-256), run as its arc.ini runs it,
//! `bcm -d <packed file> <data file>` (`known`). Like bcm.exe the output goes to a temp file
//! first, and it is passed on only once the stream's CRC matched: when anything fails here
//! (also a block bigger than `MAX_BLOCK`, or one there's no memory for), the repack's bcm.exe
//! decodes the block instead, as before. bcm.exe crashes on a stream with no blocks (it frees a
//! buffer it never allocated): that is an error here too. `ARC_UNPACK_NO_BCM=1` leaves every
//! block to bcm.exe.
//!
//! testdata/bcm holds streams made by tools/bcm_vectors.py with FitGirl's bcm.exe, and what that
//! bcm.exe decodes each to: the tests below check this decoder against them, and the inverse BWT
//! against bcm's own one-chain walk on every block of them, cut into segments many ways.
//!
//! BCM's licence (the decoder here is a port of bcm.cpp 1.25):
//!
//! > Copyright (C) 2008-2016 Ilya Muravyov
//! >
//! > Permission is hereby granted, free of charge, to any person obtaining a copy of this
//! > software and associated documentation files (the "Software"), to deal in the Software
//! > without restriction, including without limitation the rights to use, copy, modify, merge,
//! > publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons
//! > to whom the Software is furnished to do so, subject to the following conditions:
//! >
//! > The above copyright notice and this permission notice shall be included in all copies or
//! > substantial portions of the Software.
//! >
//! > THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED,
//! > INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR
//! > PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE
//! > FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
//! > OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
//! > DEALINGS IN THE SOFTWARE.

use anyhow::{Result, anyhow, bail, ensure};
use std::io::Write;
use std::path::Path;

/// FitGirl's bcm.exe (BCM 1.25, 32-bit; the same file in the repacks seen): (size, SHA-256).
const BCM_EXE: (u64, &str) = (178_688, "6590420114e863c9ca8f403d9fb59db6450875c190e7707062c853ae368dc6fd");

/// The largest block decoded here; a bigger one goes to bcm.exe. FitGirl's bcm archives are 4x4
/// with blocks of at most 256 MB, and a block takes five times its size here as in bcm.exe.
pub const MAX_BLOCK: usize = 512 << 20;

/// Whether `argv` is FitGirl's bcm.exe decoding a packed file into a data file, as arc.ini runs
/// it: `bcm -d $$arcpackedfile$$.tmp $$arcdatafile$$.tmp`.
pub fn known(argv: &[String]) -> bool {
    if std::env::var_os("ARC_UNPACK_NO_BCM").is_some() || argv.len() != 4 || argv[1] != "-d" || argv[2] != "{input}" || argv[3] != "{output}" {
        return false;
    }
    let exe = Path::new(&argv[0]);
    std::fs::metadata(exe).is_ok_and(|m| m.len() == BCM_EXE.0) && crate::stage::file_sha256(exe).as_deref() == Some(BCM_EXE.1)
}

/// The context model and the arithmetic decoder of bcm 1.25 (`struct CM` and `struct Encoder`).
struct Model<'a> {
    low: u32,
    high: u32,
    code: u32,
    input: &'a [u8],
    /// Next byte of `input`; past its end bcm's getc gives EOF (-1).
    pos: usize,
    counter0: [u16; 256],
    counter1: Box<[[u16; 256]; 256]>,
    counter2: Box<[[[u16; 17]; 256]; 2]>,
    c1: u8,
    c2: u8,
    run: i32,
}

#[inline(always)]
fn up0<const RATE: u32>(p: &mut u16) {
    *p -= *p >> RATE;
}

#[inline(always)]
fn up1<const RATE: u32>(p: &mut u16) {
    *p += (*p ^ 0xFFFF) >> RATE;
}

impl<'a> Model<'a> {
    fn new(input: &'a [u8], pos: usize) -> Model<'a> {
        let mut counter2 = Box::new([[[0u16; 17]; 256]; 2]);
        for f in counter2.iter_mut() {
            for ctx in f.iter_mut() {
                for (k, p) in ctx.iter_mut().enumerate() {
                    *p = ((k << 12) - usize::from(k == 16)) as u16;
                }
            }
        }
        Model { low: 0, high: u32::MAX, code: 0, input, pos, counter0: [1 << 15; 256], counter1: Box::new([[1 << 15; 256]; 256]), counter2, c1: 0, c2: 0, run: 0 }
    }

    /// bcm's `getc(fin)` added to the code: a byte, or EOF (-1) past the end.
    #[inline(always)]
    fn getc(&mut self) -> u32 {
        let b = self.input.get(self.pos).map_or(u32::MAX, |&b| u32::from(b));
        self.pos += 1;
        b
    }

    fn init(&mut self) {
        for _ in 0..4 {
            self.code = (self.code << 8).wrapping_add(self.getc());
        }
    }

    /// `Encoder::DecodeBit`. (`p` is under 2^18, so the 32-bit build's formula, which bcm.exe
    /// uses, gives the same `mid` as this one.)
    #[inline(always)]
    fn bit(&mut self, p: u32) -> bool {
        let mid = self.low.wrapping_add(((u64::from(self.high.wrapping_sub(self.low)) * u64::from(p)) >> 18) as u32);
        let bit = self.code <= mid;
        if bit {
            self.high = mid;
        } else {
            self.low = mid.wrapping_add(1);
        }
        while (self.low ^ self.high) < 1 << 24 {
            self.low <<= 8;
            self.high = (self.high << 8) | 255;
            self.code = (self.code << 8).wrapping_add(self.getc());
        }
        bit
    }

    /// `CM::Decode32`.
    fn word(&mut self) -> u32 {
        let mut n = 0u32;
        for _ in 0..32 {
            n = n.wrapping_add(n).wrapping_add(u32::from(self.bit(1 << 17)));
        }
        n
    }

    /// `CM::Decode`: one byte.
    #[inline(always)]
    fn byte(&mut self) -> u8 {
        if self.c1 == self.c2 {
            self.run = self.run.wrapping_add(1);
        } else {
            self.run = 0;
        }
        let f = usize::from(self.run > 2);
        let (c1, c2) = (usize::from(self.c1), usize::from(self.c2));
        let mut ctx = 1usize;
        while ctx < 256 {
            let p0 = i32::from(self.counter0[ctx]);
            let p1 = i32::from(self.counter1[c1][ctx]);
            let p2 = i32::from(self.counter1[c2][ctx]);
            let p = ((p0 + p1) * 7 + p2 + p2) >> 4;
            let j = (p >> 12) as usize;
            let x1 = i32::from(self.counter2[f][ctx][j]);
            let x2 = i32::from(self.counter2[f][ctx][j + 1]);
            let ssep = x1 + (((x2 - x1) * (p & 4095)) >> 12);
            if self.bit((ssep * 3 + p) as u32) {
                up1::<2>(&mut self.counter0[ctx]);
                up1::<4>(&mut self.counter1[c1][ctx]);
                up1::<6>(&mut self.counter2[f][ctx][j]);
                up1::<6>(&mut self.counter2[f][ctx][j + 1]);
                ctx += ctx + 1;
            } else {
                up0::<2>(&mut self.counter0[ctx]);
                up0::<4>(&mut self.counter1[c1][ctx]);
                up0::<6>(&mut self.counter2[f][ctx][j]);
                up0::<6>(&mut self.counter2[f][ctx][j + 1]);
                ctx += ctx;
            }
        }
        self.c2 = self.c1;
        self.c1 = ctx as u8;
        self.c1
    }
}

/// Decodes a bcm 1.25 stream (all of `input`) into `out`, as `bcm -d` does, with bcm's checks;
/// the stream's CRC is checked after the last byte went to `out`. The number of bytes decoded.
pub fn decode(input: &[u8], out: &mut impl Write) -> Result<u64> {
    decode_with(input, out, segment_step, || Ok(()))
}

/// `decode`, stopping at checkpoints while `pause` is paused and failing when `cancel` is set.
pub fn decode_paused(input: &[u8], out: &mut impl Write, pause: &crate::pause::Pause, cancel: &std::sync::atomic::AtomicBool) -> Result<u64> {
    decode_with(input, out, segment_step, || {
        if !pause.wait_while_paused_cancelled(cancel) {
            bail!("cancelled");
        }
        Ok(())
    })
}

/// Segments of about this many bytes (at most `MAX_SEGMENTS`).
const SEGMENT: usize = 1 << 14;
const MAX_SEGMENTS: usize = 1 << 16;

/// The step between marked values for a block of `n` bytes; more than `n`: one segment.
fn segment_step(n: usize) -> usize {
    let segments = (n / SEGMENT).clamp(1, MAX_SEGMENTS);
    n / segments + 1
}

fn decode_with(input: &[u8], out: &mut impl Write, step: impl Fn(usize) -> usize, mut checkpoint: impl FnMut() -> Result<()>) -> Result<u64> {
    ensure!(input.get(..4) == Some(b"BCM!".as_slice()), "bcm: not in BCM format");
    let mut m = Model::new(input, 4);
    m.init();
    let (mut bsize, mut buf, mut next) = (0usize, Vec::<u8>::new(), Vec::<u32>::new());
    let mut crc = crc32fast::Hasher::new();
    let mut total = 0u64;
    loop {
        checkpoint()?;
        let n = m.word() as i32;
        if n <= 0 {
            break;
        }
        let n = n as usize;
        if bsize == 0 {
            ensure!(n <= MAX_BLOCK, "bcm: blocks of {n} bytes, more than arc-unpack decodes itself");
            bsize = n;
            buf.try_reserve_exact(n).map_err(|_| anyhow!("bcm: no memory for a block of {n} bytes"))?;
        }
        let idx = m.word() as i32;
        ensure!(n <= bsize && idx >= 1 && idx as usize <= n, "bcm: the stream is corrupt (a block of {n} bytes with index {idx})");
        // (The block grows as it is decoded, so a damaged size fails before much is taken.)
        buf.clear();
        let mut count = [0u32; 256];
        while buf.len() < n {
            let end = (buf.len() + (1 << 16)).min(n);
            while buf.len() < end {
                let c = m.byte();
                buf.push(c);
                count[usize::from(c)] += 1;
            }
            // A sound stream is never read past its end (the decoder reads what the encoder
            // wrote): one that runs out is cut short or corrupt.
            ensure!(m.pos <= input.len(), "bcm: the stream is cut short or corrupt");
            checkpoint()?;
        }
        if next.len() < n {
            next.try_reserve_exact(n - next.len()).map_err(|_| anyhow!("bcm: no memory for a block of {n} bytes"))?;
            next.resize(n, 0);
        }
        let mut start = [0u32; 257];
        for (c, &k) in count.iter().enumerate() {
            start[c + 1] = start[c] + k;
        }
        unbwt(&mut buf[..n], &mut next[..n], idx as usize, &start, step(n), &mut |piece: &[u8]| {
            crc.update(piece);
            out.write_all(piece).map_err(anyhow::Error::from)
        }, &mut checkpoint)?;
        total += n as u64;
    }
    // bcm.exe frees its never-allocated buffer here and crashes.
    ensure!(bsize > 0, "bcm: a stream with no blocks (bcm.exe crashes on it)");
    let stored = m.word();
    ensure!(m.pos <= input.len(), "bcm: the stream is cut short or corrupt");
    ensure!(stored == crc.finalize(), "bcm: CRC error");
    Ok(total)
}

/// Links walked at once in the inverse BWT.
const LANES: usize = 12;
/// Marks a value where a segment starts (block sizes are under 2^31).
const FLAG: u32 = 1 << 31;
const END: u32 = u32::MAX;

/// The byte of link `s`: the bucket it sits in, `start[c] <= s < start[c + 1]`.
#[inline(always)]
fn bucket(start: &[u32; 257], s: u32) -> u8 {
    let mut c = 0usize;
    for half in [128, 64, 32, 16, 8, 4, 2, 1] {
        if start[c + half] <= s {
            c += half;
        }
    }
    c as u8
}

/// bcm's inverse BWT of `buf` (the decoded block; used for the output afterwards), with `next`
/// its link table and `start` where each byte's bucket starts; `emit` gets the output in order.
///
/// bcm builds `next[t[buf[i]]++] = i + (i >= idx)` and walks `p = next[p - 1]` from `p = idx`
/// until `p == 0`, writing `buf[p - (p >= idx)]` at each step: n steps for a sound block. The
/// value `p` goes into a link in the bucket of that byte, so the byte is also `bucket(p - 1)`
/// of the link just read. Here the values that are multiples of `step` are marked as they go
/// into the table, segment j starts at value j * step (segment 0 at `idx`) and ends at the
/// first marked value (or 0) it reaches, which it outputs; the segments are walked `LANES` at a
/// time, each into the free start of `buf`, then written in the order their ends link them.
fn unbwt(
    buf: &mut [u8],
    next: &mut [u32],
    idx: usize,
    start: &[u32; 257],
    step: usize,
    emit: &mut impl FnMut(&[u8]) -> Result<()>,
    checkpoint: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    let n = buf.len();
    let mut fill = *start;
    let mut mark = step;
    for (i, &b) in buf.iter().enumerate() {
        if i & ((1 << 20) - 1) == 0 {
            checkpoint()?;
        }
        let v = i + usize::from(i >= idx);
        let mut val = v as u32;
        if v >= mark {
            while mark < v {
                mark += step;
            }
            if v == mark {
                val |= FLAG;
                mark += step;
            }
        }
        let slot = &mut fill[usize::from(b)];
        next[*slot as usize] = val;
        *slot += 1;
    }

    // Segment j starts at value j * step; one at `idx` is segment 0's (no link holds `idx`).
    let segments = n / step + 1;
    let first = |j: usize| if j == 0 { idx } else { j * step };
    let mut todo = (0..segments).filter(|&j| j == 0 || j * step != idx);
    let (mut len, mut off, mut link) = (vec![0u32; segments], vec![0u32; segments], vec![END; segments]);
    let mut lane_p = [0usize; LANES];
    let mut lane_seg = [usize::MAX; LANES];
    let mut lane_out: [Vec<u8>; LANES] = std::array::from_fn(|_| Vec::new());
    let mut active = 0;
    for k in 0..LANES {
        if let Some(j) = todo.next() {
            (lane_p[k], lane_seg[k]) = (first(j), j);
            active += 1;
        }
    }
    // Steps taken: n for a sound chain (each link is read once), so a lane caught in a loop of
    // a broken one is stopped within n.
    let (mut taken, mut cursor, mut walked) = (0usize, 0usize, 0usize);
    while active > 0 {
        checkpoint()?;
        for k in 0..LANES {
            let seg = lane_seg[k];
            if seg == usize::MAX {
                continue;
            }
            taken += 1;
            let at = lane_p[k] - 1;
            let v = next[at];
            lane_out[k].push(bucket(start, at as u32));
            if v & FLAG == 0 && v != 0 {
                lane_p[k] = v as usize;
                continue;
            }
            // The segment ends: it goes to the free start of `buf`.
            let piece = &lane_out[k];
            ensure!(cursor + piece.len() <= n, "bcm: the stream is corrupt (its BWT links don't form one chain)");
            buf[cursor..cursor + piece.len()].copy_from_slice(piece);
            (off[seg], len[seg]) = (cursor as u32, piece.len() as u32);
            link[seg] = if v == 0 { END } else { ((v & !FLAG) as usize / step) as u32 };
            cursor += piece.len();
            walked += 1;
            lane_out[k].clear();
            match todo.next() {
                Some(j) => (lane_p[k], lane_seg[k]) = (first(j), j),
                None => {
                    lane_seg[k] = usize::MAX;
                    active -= 1;
                }
            }
        }
        ensure!(taken <= n, "bcm: the stream is corrupt (its BWT links don't form one chain)");
    }

    // Segment 0 on, along the links: every segment once, n bytes in all, ending at value 0.
    let (mut s, mut seen, mut bytes) = (0usize, 0usize, 0usize);
    loop {
        checkpoint()?;
        let l = len[s] as usize;
        ensure!(seen < walked && bytes + l <= n, "bcm: the stream is corrupt (its BWT links don't form one chain)");
        emit(&buf[off[s] as usize..off[s] as usize + l])?;
        (seen, bytes) = (seen + 1, bytes + l);
        match link[s] {
            END => break,
            t => s = t as usize,
        }
    }
    if seen != walked || bytes != n {
        bail!("bcm: the stream is corrupt (its BWT links don't form one chain)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    fn dir() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/bcm")
    }

    /// (name, decoded length and SHA-256, or None where bcm.exe fails) from expected.tsv.
    fn expected() -> Vec<(String, Option<(usize, String)>)> {
        std::fs::read_to_string(dir().join("expected.tsv"))
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .map(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                (f[0].to_string(), (f[2] != "error").then(|| (f[2].parse().unwrap(), f[3].to_string())))
            })
            .collect()
    }

    fn sha256_hex(d: &[u8]) -> String {
        crate::extract::hex(&sha2::Sha256::digest(d))
    }

    /// bcm 1.25's own decompress(), one chain, byte by byte: the reference for `unbwt`.
    fn reference(input: &[u8]) -> Result<Vec<u8>> {
        ensure!(input.get(..4) == Some(b"BCM!".as_slice()), "not in BCM format");
        let mut m = Model::new(input, 4);
        m.init();
        let (mut out, mut bsize, mut buf, mut next) = (Vec::new(), 0usize, Vec::new(), Vec::new());
        loop {
            let n = m.word() as i32;
            if n <= 0 {
                break;
            }
            let n = n as usize;
            if bsize == 0 {
                bsize = n;
                (buf, next) = (vec![0u8; n], vec![0usize; n]);
            }
            let idx = m.word() as i32;
            ensure!(n <= bsize && idx >= 1 && idx as usize <= n, "corrupt");
            let idx = idx as usize;
            let mut t = [0usize; 257];
            for b in &mut buf[..n] {
                *b = m.byte();
                t[usize::from(*b) + 1] += 1;
            }
            for i in 1..256 {
                t[i] += t[i - 1];
            }
            for i in 0..n {
                let c = usize::from(buf[i]);
                next[t[c]] = i + usize::from(i >= idx);
                t[c] += 1;
            }
            let mut p = idx;
            while p != 0 {
                p = next[p - 1];
                out.push(buf[p - usize::from(p >= idx)]);
            }
        }
        ensure!(bsize > 0, "no blocks");
        ensure!(m.word() == crc32fast::hash(&out), "CRC error");
        Ok(out)
    }

    #[test]
    fn decodes_what_bcm_exe_decodes() {
        let cases = expected();
        assert!(cases.len() >= 9);
        for (name, want) in cases {
            let data = std::fs::read(dir().join(format!("{name}.bcm"))).unwrap();
            let mut out = Vec::new();
            let got = decode(&data, &mut out);
            match want {
                Some((len, sha)) => {
                    assert_eq!(got.unwrap() as usize, len, "{name}");
                    assert_eq!((out.len(), sha256_hex(&out)), (len, sha), "{name}");
                    assert_eq!(reference(&data).unwrap(), out, "{name}");
                }
                None => assert!(got.is_err() && reference(&data).is_err(), "{name}"),
            }
        }
    }

    /// The inverse BWT cut into segments every possible way that matters: one byte each, a few
    /// bytes, more segments than lanes, fewer, one (`step` past the block).
    #[test]
    fn any_segmenting_gives_bcms_chain() {
        for (name, want) in expected() {
            let Some((len, sha)) = want else { continue };
            let data = std::fs::read(dir().join(format!("{name}.bcm"))).unwrap();
            for step in [1, 2, 3, 5, 7, 64, 1000, 4097, len / 13 + 1, len + 1, usize::MAX / 4] {
                let mut out = Vec::new();
                decode_with(&data, &mut out, |n| step.min(n + 1).max(1), || Ok(())).unwrap_or_else(|e| panic!("{name}, step {step}: {e:#}"));
                assert_eq!(sha256_hex(&out), sha, "{name}, step {step}");
            }
        }
    }

    /// Damaged streams fail (as bcm.exe does, with "File corrupted!" or "CRC error!") or, where
    /// the change is in the slack of the arithmetic code's last bytes, decode to exactly what the
    /// sound one does (bcm.exe's arithmetic is the same); they never hang or panic. A changed byte
    /// anywhere after the first block's size in a small stream (a changed size can ask for
    /// hundreds of MB, which bcm.exe too would take), the tag, a cut.
    #[test]
    fn damaged_streams_fail_or_decode_the_same() {
        for name in ["zeros-then-text", "text-1m-b1"] {
            let data = std::fs::read(dir().join(format!("{name}.bcm"))).unwrap();
            let mut sound = Vec::new();
            decode(&data, &mut sound).unwrap();
            let at: Vec<usize> = if data.len() < 4096 { (0..4).chain(16..data.len()).collect() } else { vec![0, 40, data.len() / 2, data.len() - 4, data.len() - 1] };
            for i in at {
                for flip in [0x01u8, 0x80, 0xFF] {
                    let mut d = data.clone();
                    d[i] ^= flip;
                    let mut out = Vec::new();
                    if decode(&d, &mut out).is_ok() {
                        assert!(out == sound, "{name}: byte {i} ^ {flip:#x} decoded {} other bytes", out.len());
                    }
                }
            }
            for cut in [0, 3, data.len() / 2] {
                assert!(decode(&data[..cut], &mut Vec::new()).is_err(), "{name}: cut at {cut}");
            }
            let mut d = data.clone();
            d[data.len() / 2] ^= 0x55;
            assert!(decode(&d, &mut Vec::new()).is_err(), "{name}: middle byte");
        }
    }

    #[test]
    fn only_fitgirls_bcm_exe_as_arc_ini_runs_it() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let tmp = std::env::temp_dir().join(format!("arcunp-bcm-known-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let fake = tmp.join("bcm.exe");
        std::fs::write(&fake, vec![0u8; BCM_EXE.0 as usize]).unwrap();
        let exe = fake.to_string_lossy().into_owned();
        // Same size, other bytes.
        assert!(!known(&args(&[&exe, "-d", "{input}", "{output}"])));
        assert!(!known(&args(&["bcm.exe", "-d", "{input}", "{output}"])));
        assert!(!known(&args(&[&exe, "-d", "{input}"])));
        assert!(!known(&args(&[&exe, "{input}", "{output}", "-d"])));
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn buckets_skip_empty_bytes() {
        let mut start = [0u32; 257];
        // Bytes 3 (2 links), 7 (1), 255 (4); all others empty.
        for c in 0..256 {
            start[c + 1] = start[c] + match c {
                3 => 2,
                7 => 1,
                255 => 4,
                _ => 0,
            };
        }
        let got: Vec<u8> = (0..7).map(|s| bucket(&start, s)).collect();
        assert_eq!(got, [3, 3, 7, 255, 255, 255, 255]);
    }
}
