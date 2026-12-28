use super::{file, Path, Res, INVALID};
use std::io::{BufWriter, Write};

fn dimensions(mut b: &[u8]) -> Option<(u16, u16, u8)> {
    b = b.strip_prefix(&[255, 216])?;
    loop {
        b = b.strip_prefix(&[255])?;
        while b.first() == Some(&255) {
            b = &b[1..];
        }
        let marker = *b.first()?;
        let len = u16::from_be_bytes([*b.get(1)?, *b.get(2)?]) as usize;
        let seg = b.get(3..1 + len)?;
        match marker {
            0xc0..=0xc2 => {
                let [8, h1, h2, w1, w2, c @ (1 | 3), ..] = *seg else {
                    return None;
                };
                let w = u16::from_be_bytes([w1, w2]);
                let h = u16::from_be_bytes([h1, h2]);
                return (w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 50_000_000)
                    .then_some((w, h, c));
            }
            0xda | 0xd9 => return None,
            _ => b = &b[1 + len..],
        }
    }
}

// Hex keeps image bytes out of the PostScript parser even for malformed JPEGs.
pub fn write(dir: &Path, names: &[String]) -> Res<()> {
    let mut out = BufWriter::new(file(std::fs::File::create(dir.join("images.ps")))?);
    for name in names {
        let bytes = file(std::fs::read(dir.join(name)))?;
        let (w, h, c) = dimensions(&bytes).ok_or(INVALID)?;
        let (color, decode) = if c == 1 {
            ("Gray", "0 1")
        } else {
            ("RGB", "0 1 0 1 0 1")
        };
        file(writeln!(
            out,
            "<< /PageSize [{w} {h}] >> setpagedevice
{w} {h} scale /Device{color} setcolorspace
{{ /src currentfile /ASCIIHexDecode filter def
<< /ImageType 1 /Width {w} /Height {h} /BitsPerComponent 8 /Decode [{decode}]
/ImageMatrix [{w} 0 0 -{h} 0 {h}] /DataSource src /DCTDecode filter >> image
src flushfile showpage }} exec"
        ))?;
        let digits = b"0123456789ABCDEF";
        for b in bytes {
            file(out.write_all(&[digits[(b >> 4) as usize], digits[(b & 15) as usize]]))?;
        }
        file(writeln!(out, ">"))?;
    }
    file(out.flush())
}
