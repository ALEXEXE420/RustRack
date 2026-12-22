//! Das VNC-Protokoll (RFB 3.8), soweit der Bildschirm es braucht: rohe Pixel, CopyRect, ZRLE und Größenwechsel.

use crate::link::Link;
use anyhow::{Result, bail, ensure};
use flate2::{Decompress, FlushDecompress};
use futures::channel::mpsc::UnboundedSender;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

/// Pixel als Blau, Grün, Rot, Deckkraft
#[derive(Debug, Clone)]
pub struct Frame {
    pub w: u16,
    pub h: u16,
    pub data: Vec<u8>,
}

pub enum Input {
    Key { down: bool, sym: u32 },
    Pointer { buttons: u8, x: u16, y: u16 },
}

const ZRLE: i32 = 16;
const COPY: i32 = 1;
const RAW: i32 = 0;
const RESIZE: i32 = -223;

impl Frame {
    fn new(w: u16, h: u16) -> Result<Frame> {
        ensure!(w > 0 && h > 0 && u32::from(w) * u32::from(h) <= 8192 * 8192, "ungültige Bildschirmgröße {w}×{h}");
        Ok(Frame { w, h, data: [0, 0, 0, 255].repeat(usize::from(w) * usize::from(h)) })
    }

    /// Byte-Position; die Aufrufer prüfen vorher, dass das Rechteck im Bild liegt.
    fn at(&self, x: usize, y: usize) -> usize {
        (y * usize::from(self.w) + x) * 4
    }

    fn fits(&self, x: u16, y: u16, w: u16, h: u16) -> Result<()> {
        ensure!(u32::from(x) + u32::from(w) <= self.w.into() && u32::from(y) + u32::from(h) <= self.h.into(), "Rechteck außerhalb des Bildschirms");
        Ok(())
    }

    fn raw(&mut self, (x, y, w, h): (u16, u16, u16, u16), px: &[u8]) {
        let n = usize::from(w) * 4;
        for row in 0..usize::from(h) {
            let a = self.at(x.into(), usize::from(y) + row);
            for (d, s) in self.data[a..a + n].chunks_exact_mut(4).zip(px[row * n..].chunks_exact(4)) {
                d[..3].copy_from_slice(&s[..3]);
            }
        }
    }

    fn copy(&mut self, (x, y, w, h): (u16, u16, u16, u16), sx: u16, sy: u16) {
        let n = usize::from(w) * 4;
        // Überlappen sich Quelle und Ziel, entscheidet die Richtung, dass nichts vor dem Lesen überschrieben wird
        let mut rows: Vec<usize> = (0..h.into()).collect();
        if y > sy {
            rows.reverse();
        }
        for r in rows {
            let (from, to) = (self.at(sx.into(), usize::from(sy) + r), self.at(x.into(), usize::from(y) + r));
            self.data.copy_within(from..from + n, to);
        }
    }

    /// Ausgepackte ZRLE-Daten: Kacheln zu 64×64 Pixeln
    fn zrle(&mut self, (x, y, w, h): (u16, u16, u16, u16), data: &[u8]) -> Result<()> {
        let mut r = Reader(data);
        for ty in (0..usize::from(h)).step_by(64) {
            for tx in (0..usize::from(w)).step_by(64) {
                let (tw, th) = (64.min(usize::from(w) - tx), 64.min(usize::from(h) - ty));
                let mut tile: Vec<[u8; 3]> = Vec::with_capacity(tw * th);
                let total = tw * th;
                let kind = r.u8()?;
                match kind {
                    0 => {
                        for _ in 0..total {
                            tile.push(r.pixel()?);
                        }
                    }
                    1 => tile.resize(total, r.pixel()?),
                    2..=16 => {
                        let palette = r.palette(kind)?;
                        let bits = match kind {
                            2 => 1,
                            3 | 4 => 2,
                            _ => 4,
                        };
                        for _ in 0..th {
                            let mut left = tw;
                            while left > 0 {
                                let b = r.u8()?;
                                for i in 0..(8 / bits).min(left) {
                                    let idx = b >> (8 - bits * (i + 1)) & ((1 << bits) - 1);
                                    tile.push(pick(&palette, idx)?);
                                }
                                left = left.saturating_sub(8 / bits);
                            }
                        }
                    }
                    128 => {
                        while tile.len() < total {
                            let p = r.pixel()?;
                            let n = r.run()?;
                            ensure!(tile.len() + n <= total, "fehlerhafte Bilddaten");
                            tile.resize(tile.len() + n, p);
                        }
                    }
                    130..=255 => {
                        let palette = r.palette(kind - 128)?;
                        while tile.len() < total {
                            let b = r.u8()?;
                            let n = if b & 128 != 0 { r.run()? } else { 1 };
                            ensure!(tile.len() + n <= total, "fehlerhafte Bilddaten");
                            tile.resize(tile.len() + n, pick(&palette, b & 127)?);
                        }
                    }
                    _ => bail!("unbekannte Bildkachel {kind}"),
                }
                for (row, line) in tile.chunks_exact(tw).enumerate() {
                    let a = self.at(usize::from(x) + tx, usize::from(y) + ty + row);
                    for (d, s) in self.data[a..a + tw * 4].chunks_exact_mut(4).zip(line) {
                        d[..3].copy_from_slice(s);
                    }
                }
            }
        }
        Ok(())
    }
}

fn pick(palette: &[[u8; 3]], i: u8) -> Result<[u8; 3]> {
    palette.get(usize::from(i)).copied().ok_or_else(|| anyhow::anyhow!("fehlerhafte Farbtabelle"))
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn u8(&mut self) -> Result<u8> {
        let (a, rest) = self.0.split_first().ok_or_else(|| anyhow::anyhow!("Bilddaten abgeschnitten"))?;
        self.0 = rest;
        Ok(*a)
    }
    fn pixel(&mut self) -> Result<[u8; 3]> {
        Ok([self.u8()?, self.u8()?, self.u8()?])
    }
    fn palette(&mut self, n: u8) -> Result<Vec<[u8; 3]>> {
        (0..n).map(|_| self.pixel()).collect()
    }
    fn run(&mut self) -> Result<usize> {
        let mut n = 1;
        loop {
            let b = self.u8()?;
            n += usize::from(b);
            if b != 255 {
                return Ok(n);
            }
        }
    }
}

fn inflate(z: &mut Decompress, mut input: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 4 + 1024);
    loop {
        if out.len() == out.capacity() {
            out.reserve(out.capacity());
        }
        let (i, o) = (z.total_in(), out.len());
        z.decompress_vec(input, &mut out, FlushDecompress::Sync)?;
        input = &input[(z.total_in() - i) as usize..];
        ensure!(out.len() <= limit, "Bilddaten zu groß");
        if input.is_empty() && out.len() < out.capacity() {
            return Ok(out);
        }
        ensure!((z.total_in() - i) as usize + out.len() - o > 0, "Bilddaten beschädigt");
    }
}

pub async fn run(link: Link, input: mpsc::UnboundedReceiver<Input>, frames: UnboundedSender<Frame>) -> Result<()> {
    let (_, r, w) = link.open(rustrack_shared::Op::ScreenOpen).await?;
    session(r, w, input, frames).await
}

async fn session(
    mut r: impl AsyncRead + Send + Unpin + 'static,
    mut w: impl AsyncWrite + Unpin,
    mut input: mpsc::UnboundedReceiver<Input>,
    frames: UnboundedSender<Frame>,
) -> Result<()> {
    let mut version = [0; 12];
    r.read_exact(&mut version).await?;
    ensure!(&version[..4] == b"RFB ", "kein VNC-Server");
    w.write_all(b"RFB 003.008\n").await?;
    let n = r.read_u8().await?;
    let mut types = vec![0; n.into()];
    r.read_exact(&mut types).await?;
    ensure!(types.contains(&1), "Der VNC-Server verlangt eine eigene Anmeldung.");
    w.write_all(&[1]).await?;
    ensure!(r.read_u32().await? == 0, "Der VNC-Server lehnt die Verbindung ab.");
    w.write_all(&[1]).await?; // gemeinsam nutzen
    let mut frame = Frame::new(r.read_u16().await?, r.read_u16().await?)?;
    let mut skip = [0; 16];
    r.read_exact(&mut skip).await?;
    let name = r.read_u32().await?;
    skip_bytes(&mut r, name).await?;

    // 32 Bit, Farbtiefe 24, kleinstes Byte zuerst, echte Farben: im Speicher Blau, Grün, Rot
    w.write_all(&[0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]).await?;
    let mut enc = vec![2, 0, 0, 4];
    for e in [ZRLE, COPY, RAW, RESIZE] {
        enc.extend(e.to_be_bytes());
    }
    w.write_all(&enc).await?;
    w.write_all(&request(false, &frame)).await?;

    // Lesen läuft für sich: Eine Nachricht darf nicht mittendrin abgebrochen werden, nur weil jemand tippt
    let (done, mut ready) = mpsc::channel::<(u16, u16)>(1);
    let mut reading = tokio::spawn(async move {
        let mut z = Decompress::new(true);
        loop {
            match r.read_u8().await? {
                0 => {
                    r.read_u8().await?;
                    let mut left = r.read_u16().await?;
                    while left > 0 {
                        left -= 1;
                        rect(&mut r, &mut frame, &mut z).await?;
                    }
                    if frames.unbounded_send(frame.clone()).is_err() || done.send((frame.w, frame.h)).await.is_err() {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
                1 => {
                    skip_bytes(&mut r, 3).await?;
                    let n = r.read_u16().await?;
                    skip_bytes(&mut r, u32::from(n) * 6).await?;
                }
                2 => {}
                3 => {
                    skip_bytes(&mut r, 3).await?;
                    let n = r.read_u32().await?;
                    skip_bytes(&mut r, n).await?;
                }
                m => bail!("unbekannte VNC-Nachricht {m}"),
            }
        }
    });
    let result = loop {
        tokio::select! {
            r = &mut reading => break r?,
            Some((fw, fh)) = ready.recv() => {
                // höchstens etwa 30 Bilder je Sekunde
                tokio::time::sleep(Duration::from_millis(30)).await;
                w.write_all(&request(true, &Frame { w: fw, h: fh, data: vec![] })).await?;
            }
            i = input.recv() => match i {
                None => break Ok(()),
                Some(Input::Key { down, sym }) => {
                    let mut m = vec![4, down.into(), 0, 0];
                    m.extend(sym.to_be_bytes());
                    w.write_all(&m).await?;
                }
                Some(Input::Pointer { buttons, x, y }) => {
                    let ([a, b], [c, d]) = (x.to_be_bytes(), y.to_be_bytes());
                    w.write_all(&[5, buttons, a, b, c, d]).await?;
                }
            }
        }
    };
    reading.abort();
    result
}

fn request(incremental: bool, f: &Frame) -> Vec<u8> {
    let mut m = vec![3, incremental.into(), 0, 0, 0, 0];
    m.extend(f.w.to_be_bytes());
    m.extend(f.h.to_be_bytes());
    m
}

async fn skip_bytes(r: &mut (impl AsyncRead + Unpin), n: u32) -> Result<()> {
    ensure!(n <= 16 * 1024 * 1024, "VNC-Nachricht zu groß");
    tokio::io::copy(&mut r.take(n.into()), &mut tokio::io::sink()).await?;
    Ok(())
}

async fn rect(r: &mut (impl AsyncRead + Unpin), f: &mut Frame, z: &mut Decompress) -> Result<()> {
    let (x, y, w, h) = (r.read_u16().await?, r.read_u16().await?, r.read_u16().await?, r.read_u16().await?);
    let encoding = r.read_i32().await?;
    if encoding == RESIZE {
        *f = Frame::new(w, h)?;
        return Ok(());
    }
    f.fits(x, y, w, h)?;
    let size = usize::from(w) * usize::from(h) * 4;
    match encoding {
        RAW => {
            let mut data = vec![0; size];
            r.read_exact(&mut data).await?;
            f.raw((x, y, w, h), &data);
        }
        COPY => {
            let (sx, sy) = (r.read_u16().await?, r.read_u16().await?);
            f.fits(sx, sy, w, h)?;
            f.copy((x, y, w, h), sx, sy);
        }
        ZRLE => {
            let n = r.read_u32().await? as usize;
            ensure!(n <= 2 * size + 65536, "Bilddaten zu groß");
            let mut data = vec![0; n];
            r.read_exact(&mut data).await?;
            let data = inflate(z, &data, 2 * size + 65536)?;
            f.zrle((x, y, w, h), &data)?;
        }
        e => bail!("unbekannte Bildkodierung {e}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixels(f: &Frame) -> Vec<u8> {
        f.data.chunks(4).map(|p| p[0]).collect()
    }

    #[test]
    fn tiles_of_every_kind() {
        let c = |v: u8| [v, 0, 0];
        let mut cases: Vec<(Vec<u8>, Vec<u8>)> = vec![([&[0][..], &c(1), &c(2), &c(3), &c(4), &c(5), &c(6)].concat(), vec![1, 2, 3, 4, 5, 6])];
        cases.push(([&[1][..], &c(9)].concat(), vec![9; 6]));
        cases.push(([&[2][..], &c(7), &c(8), &[0b0100_0000, 0b1010_0000]].concat(), vec![7, 8, 7, 8, 7, 8]));
        cases.push(([&[128][..], &c(5), &[3], &c(6), &[1]].concat(), vec![5, 5, 5, 5, 6, 6]));
        cases.push(([&[130][..], &c(1), &c(2), &[0, 129, 3, 0]].concat(), vec![1, 2, 2, 2, 2, 1]));
        for (data, want) in cases {
            let mut f = Frame::new(3, 2).unwrap();
            f.zrle((0, 0, 3, 2), &data).unwrap();
            assert_eq!(pixels(&f), want, "{data:?}");
            assert!(f.zrle((0, 0, 3, 2), &data[..data.len() - 1]).is_err(), "abgeschnitten: {data:?}");
        }
        let mut f = Frame::new(3, 2).unwrap();
        assert!(f.zrle((0, 0, 3, 2), &[128, 1, 0, 0, 255, 255, 0]).is_err(), "Lauf über die Kachel hinaus");
        assert!(f.fits(1, 0, 3, 1).is_err());
    }

    #[test]
    fn overlapping_copies_move_everything() {
        let mut f = Frame::new(1, 4).unwrap();
        for i in 0..4 {
            f.data[i * 4] = i as u8;
        }
        f.copy((0, 1, 1, 3), 0, 0);
        assert_eq!(pixels(&f), [0, 0, 1, 2]);
    }

    #[test]
    fn inflate_continues_across_rectangles() {
        use flate2::{Compress, Compression, FlushCompress};
        let (mut c, mut z) = (Compress::new(Compression::default(), true), Decompress::new(true));
        for part in [vec![7u8; 100_000], (0..=255).cycle().take(5000).collect()] {
            let mut packed = Vec::with_capacity(200_000);
            c.compress_vec(&part, &mut packed, FlushCompress::Sync).unwrap();
            assert_eq!(inflate(&mut z, &packed, 1 << 20).unwrap(), part);
        }
    }
}
