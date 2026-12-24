//! Text out of files: plain text as is, HTML without markup, PDF through
//! `pdftotext` (poppler, argv-only, time- and size-capped).

use std::path::Path;
use std::time::Duration;

use tokio::io::AsyncReadExt;

pub const PDF_TIMEOUT: Duration = Duration::from_secs(60);
pub const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub title: String,
    pub text: String,
}

fn ext(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn file_title(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string()
}

pub async fn extract(path: &Path) -> Result<Extracted, String> {
    let kind = ext(path);
    let (text, title) = match kind.as_str() {
        "pdf" => (pdf(path).await?, None),
        "html" | "htm" => {
            let raw = read_text(path).await?;
            let title = html_title(&raw);
            (html_to_text(&raw), title)
        }
        _ => {
            let raw = read_text(path).await?;
            let title = if matches!(kind.as_str(), "md" | "markdown") {
                md_title(&raw)
            } else {
                None
            };
            (raw, title)
        }
    };
    Ok(Extracted {
        title: title
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| file_title(path)),
        text,
    })
}

async fn read_text(path: &Path) -> Result<String, String> {
    let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
    if bytes.len() > MAX_TEXT_BYTES {
        return Err("larger than 8 MiB of text".into());
    }
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return Err("looks binary".into());
    }
    let s = String::from_utf8_lossy(&bytes);
    Ok(s.trim_start_matches('\u{feff}').to_string())
}

/// PDFKit through the scripting host every Mac has; the path is an argument, never code.
#[cfg(target_os = "macos")]
const PDFKIT: &str = "ObjC.import('PDFKit');
function run(argv) {
  const doc = $.PDFDocument.alloc.initWithURL($.NSURL.fileURLWithPath(argv[0]));
  if (doc.isNil()) throw new Error('not a readable PDF');
  return ObjC.unwrap(doc.string) || '';
}";

async fn pdf(path: &Path) -> Result<String, String> {
    let mut poppler = tokio::process::Command::new("pdftotext");
    poppler.args(["-q", "-enc", "UTF-8"]).arg(path).arg("-");
    match output_of("pdftotext", poppler).await {
        Err(Failed::NotInstalled) => {}
        done => return done.map_err(|e| e.text("pdftotext")),
    }
    #[cfg(target_os = "macos")]
    {
        let mut script = tokio::process::Command::new("/usr/bin/osascript");
        script.args(["-l", "JavaScript", "-e", PDFKIT]).arg(path);
        output_of("PDFKit", script)
            .await
            .map_err(|e| e.text("PDFKit"))
    }
    #[cfg(not(target_os = "macos"))]
    Err(Failed::NotInstalled.text("pdftotext"))
}

enum Failed {
    NotInstalled,
    Other(String),
}

impl Failed {
    fn text(self, tool: &str) -> String {
        match self {
            Failed::NotInstalled => {
                format!("{tool} not installed (poppler); PDFs are skipped")
            }
            Failed::Other(why) => why,
        }
    }
}

/// what a program prints, up to [`MAX_TEXT_BYTES`] and within [`PDF_TIMEOUT`]
async fn output_of(name: &str, mut cmd: tokio::process::Command) -> Result<String, Failed> {
    let other = |e: std::io::Error| Failed::Other(format!("{name}: {e}"));
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Failed::NotInstalled,
            _ => other(e),
        })?;
    let out = child
        .stdout
        .take()
        .ok_or_else(|| Failed::Other(format!("{name}: no stdout")))?;
    let run = async {
        let mut buf = Vec::new();
        out.take(MAX_TEXT_BYTES as u64)
            .read_to_end(&mut buf)
            .await
            .map_err(other)?;
        // a cut text is fine, a damaged file is an error and not an empty document
        if buf.len() < MAX_TEXT_BYTES {
            let status = child.wait().await.map_err(other)?;
            if !status.success() && buf.is_empty() {
                return Err(Failed::Other(format!("{name} cannot read this file")));
            }
        }
        Ok(buf)
    };
    let buf = tokio::time::timeout(PDF_TIMEOUT, run)
        .await
        .map_err(|_| Failed::Other(format!("{name} timed out")))??;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn md_title(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("# "))
        .map(|t| t.trim().to_string())
}

fn html_title(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let open_end = lower[start..].find('>')? + start + 1;
    let end = lower[open_end..].find("</title")? + open_end;
    Some(decode_entities(raw[open_end..end].trim()))
}

fn decode_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Drop tags, comments, `<script>`/`<style>`/`<title>` bodies (the title
/// is extracted separately); block tags become line
/// breaks so paragraphs survive into chunking.
pub fn html_to_text(raw: &str) -> String {
    const BLOCK: [&str; 16] = [
        "p", "div", "br", "li", "ul", "ol", "tr", "h1", "h2", "h3", "h4", "h5", "h6", "section",
        "article", "table",
    ];
    let mut out = String::with_capacity(raw.len() / 2);
    let mut rest = raw;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        rest = &rest[lt..];
        if rest.starts_with("<!--") {
            rest = rest.find("-->").map(|i| &rest[i + 3..]).unwrap_or("");
            continue;
        }
        let Some(gt) = rest.find('>') else {
            rest = "";
            break;
        };
        let tag = rest[1..gt].trim_start_matches('/').trim();
        let name: String = tag
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        rest = &rest[gt + 1..];
        if (name == "script" || name == "style" || name == "title")
            && !rest.is_empty()
            && !raw[..raw.len() - rest.len()].ends_with("/>")
        {
            let close = format!("</{name}");
            let lower = rest.to_ascii_lowercase();
            rest = match lower.find(&close) {
                Some(i) => rest[i..]
                    .find('>')
                    .map(|j| &rest[i + j + 1..])
                    .unwrap_or(""),
                None => "",
            };
            continue;
        }
        if BLOCK.contains(&name.as_str()) {
            out.push('\n');
        }
    }
    out.push_str(rest);
    decode_entities(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_text_and_title() {
        let raw = "<html><head><title>My &amp; Page</title><style>p{color:red}</style>\
                   <script>var x='<p>no</p>';</script></head><body><!-- hidden -->\
                   <h1>Hello</h1><p>First&nbsp;para</p><div>Second <b>bold</b></div></body></html>";
        let t = html_to_text(raw);
        assert!(t.contains("Hello\n"), "{t:?}");
        assert!(t.contains("First para"));
        assert!(t.contains("Second bold"));
        assert!(
            !t.contains("color")
                && !t.contains("var x")
                && !t.contains("hidden")
                && !t.contains("no")
        );
        assert!(!t.contains("My & Page"), "title is not body text: {t:?}");
        assert_eq!(html_title(raw).as_deref(), Some("My & Page"));
    }

    #[tokio::test]
    async fn markdown_title_and_binary_refusal() {
        let dir = std::env::temp_dir().join(format!("idx-ex-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let md = dir.join("note.md");
        std::fs::write(&md, "\u{feff}intro\n# Real Title\nbody").unwrap();
        let e = extract(&md).await.unwrap();
        assert_eq!(e.title, "Real Title");
        assert!(e.text.starts_with("intro"));
        let txt = dir.join("plain.txt");
        std::fs::write(&txt, "just text").unwrap();
        assert_eq!(extract(&txt).await.unwrap().title, "plain");
        let bin = dir.join("x.txt");
        std::fs::write(&bin, [0u8, 1, 2, 3]).unwrap();
        assert!(extract(&bin).await.unwrap_err().contains("binary"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn pdf_through_pdftotext_when_installed() {
        if std::process::Command::new("pdftotext")
            .arg("-v")
            .output()
            .is_err()
        {
            eprintln!("pdftotext not installed; skipping");
            return;
        }
        // A one-page PDF with the text "Hello PDF" (Helvetica, uncompressed).
        let pdf = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n\
2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n\
3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 100]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>endobj\n\
4 0 obj<</Length 41>>stream\nBT /F1 18 Tf 20 40 Td (Hello PDF) Tj ET\nendstream endobj\n\
5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\n\
trailer<</Root 1 0 R>>\n%%EOF\n";
        let dir = std::env::temp_dir().join(format!("idx-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("doc.pdf");
        std::fs::write(&p, pdf).unwrap();
        let e = extract(&p).await.unwrap();
        assert!(e.text.contains("Hello PDF"), "{:?}", e.text);
        assert_eq!(e.title, "doc");
        std::fs::write(&p, "not a PDF").unwrap();
        assert!(extract(&p).await.is_err(), "a damaged file is an error");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
