//! PNG text chunks: cjxl keeps `eXIf` and the XMP `iTXt`, but silently drops every other
//! `tEXt`/`zTXt`/`iTXt` (Stable Diffusion `parameters`, ComfyUI `workflow`, `Comment`, ...).
//! This module rewrites the PNG chunk list in memory so those texts travel inside the XMP packet.
//! Image data (IDAT/fdAT) is copied byte for byte.

use std::io::Read;

use base64::Engine as _;

pub const XMP_KEYWORD: &str = "XML:com.adobe.xmp";
pub const NS_URI: &str = "https://jxl-tool.invalid/ns/pngtext/1.0/";

#[derive(Clone, Debug, PartialEq)]
pub struct TextChunk {
    pub chunk: String,
    pub keyword: String,
    pub text: String,
    pub lang: String,
    pub translated: String,
}

struct Chunk<'a> {
    ty: [u8; 4],
    data: &'a [u8],
    raw: &'a [u8],
}

fn chunks(png: &[u8]) -> Option<Vec<Chunk<'_>>> {
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 8;
    while i + 12 <= png.len() {
        let len = u32::from_be_bytes(png[i..i + 4].try_into().ok()?) as usize;
        let end = i.checked_add(12)?.checked_add(len)?;
        if end > png.len() {
            return None;
        }
        let ty: [u8; 4] = png[i + 4..i + 8].try_into().ok()?;
        out.push(Chunk { ty, data: &png[i + 8..i + 8 + len], raw: &png[i..end] });
        i = end;
        if &ty == b"IEND" {
            break;
        }
    }
    Some(out)
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| c as char).collect()
}

fn inflate(b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(b).read_to_end(&mut out).ok()?;
    Some(out)
}

fn parse_text(ty: &[u8; 4], data: &[u8]) -> Option<TextChunk> {
    let nul = data.iter().position(|&c| c == 0)?;
    let keyword = latin1(&data[..nul]);
    let rest = &data[nul + 1..];
    match ty {
        b"tEXt" => Some(TextChunk { chunk: "tEXt".into(), keyword, text: latin1(rest), lang: String::new(), translated: String::new() }),
        b"zTXt" => {
            let body = inflate(rest.get(1..)?)?;
            Some(TextChunk { chunk: "zTXt".into(), keyword, text: latin1(&body), lang: String::new(), translated: String::new() })
        }
        b"iTXt" => {
            let compressed = *rest.first()? != 0;
            let rest = rest.get(2..)?;
            let l = rest.iter().position(|&c| c == 0)?;
            let lang = String::from_utf8_lossy(&rest[..l]).to_string();
            let rest = &rest[l + 1..];
            let t = rest.iter().position(|&c| c == 0)?;
            let translated = String::from_utf8_lossy(&rest[..t]).to_string();
            let body = &rest[t + 1..];
            let body = if compressed { inflate(body)? } else { body.to_vec() };
            Some(TextChunk { chunk: "iTXt".into(), keyword, text: String::from_utf8_lossy(&body).to_string(), lang, translated })
        }
        _ => None,
    }
}

/// Chunks cjxl understands itself (and therefore keeps).
fn handled_by_cjxl(t: &TextChunk) -> bool {
    t.keyword == XMP_KEYWORD || t.keyword == "Raw profile type exif" || t.keyword == "Raw profile type xmp"
}

/// Text chunks that cjxl would drop.
pub fn droppable_text(png: &[u8]) -> Vec<TextChunk> {
    let Some(cs) = chunks(png) else { return Vec::new() };
    cs.iter()
        .filter(|c| matches!(&c.ty, b"tEXt" | b"zTXt" | b"iTXt"))
        .filter_map(|c| parse_text(&c.ty, c.data))
        .filter(|t| !handled_by_cjxl(t))
        .collect()
}

fn xml_ok(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r') || (c >= ' ' && c != '\u{FFFE}' && c != '\u{FFFF}')
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\r' => o.push_str("&#xD;"),
            c => o.push(c),
        }
    }
    o
}

/// The `rdf:Description` block carrying the texts. `skip_dc` avoids duplicating fields an
/// existing packet already has.
fn description(texts: &[TextChunk], existing: &str) -> String {
    let mut d = String::new();
    d.push_str(&format!(
        "  <rdf:Description rdf:about=\"\" xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" \
         xmlns:jxltool=\"{NS_URI}\">\n"
    ));
    let first = |k: &str| texts.iter().find(|t| t.keyword.eq_ignore_ascii_case(k) && t.text.chars().all(xml_ok));
    let has = |tag: &str| existing.contains(&format!("<{tag}")) || existing.contains(&format!("{tag}="));
    let alt = |tag: &str, v: &str| {
        format!("   <{tag}><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></{tag}>\n", esc(v))
    };
    if let Some(t) = first("Title").filter(|_| !has("dc:title")) {
        d.push_str(&alt("dc:title", &t.text));
    }
    if let Some(t) = first("Description").filter(|_| !has("dc:description")) {
        d.push_str(&alt("dc:description", &t.text));
    }
    if let Some(t) = first("Copyright").filter(|_| !has("dc:rights")) {
        d.push_str(&alt("dc:rights", &t.text));
    }
    if let Some(t) = first("Author").filter(|_| !has("dc:creator")) {
        d.push_str(&format!("   <dc:creator><rdf:Seq><rdf:li>{}</rdf:li></rdf:Seq></dc:creator>\n", esc(&t.text)));
    }
    if let Some(t) = first("Software").filter(|_| !has("xmp:CreatorTool")) {
        d.push_str(&format!("   <xmp:CreatorTool>{}</xmp:CreatorTool>\n", esc(&t.text)));
    }
    if let Some(t) = first("Creation Time").filter(|_| !has("xmp:CreateDate")) {
        let parsed = chrono::DateTime::parse_from_rfc2822(t.text.trim())
            .or_else(|_| chrono::DateTime::parse_from_rfc3339(t.text.trim()))
            .ok();
        if let Some(dt) = parsed {
            d.push_str(&format!("   <xmp:CreateDate>{}</xmp:CreateDate>\n", dt.to_rfc3339()));
        }
    }
    // Every chunk, verbatim, so nothing is lost and the original texts can be restored.
    d.push_str("   <jxltool:PNGText>\n    <rdf:Seq>\n");
    for t in texts {
        d.push_str("     <rdf:li rdf:parseType=\"Resource\">\n");
        d.push_str(&format!("      <jxltool:chunk>{}</jxltool:chunk>\n", t.chunk));
        d.push_str(&format!("      <jxltool:keyword>{}</jxltool:keyword>\n", esc(&t.keyword)));
        if !t.lang.is_empty() {
            d.push_str(&format!("      <jxltool:lang>{}</jxltool:lang>\n", esc(&t.lang)));
        }
        if !t.translated.is_empty() {
            d.push_str(&format!("      <jxltool:translated>{}</jxltool:translated>\n", esc(&t.translated)));
        }
        if t.text.chars().all(xml_ok) {
            d.push_str(&format!("      <jxltool:value>{}</jxltool:value>\n", esc(&t.text)));
        } else {
            let b64 = base64::engine::general_purpose::STANDARD.encode(t.text.as_bytes());
            d.push_str("      <jxltool:encoding>base64</jxltool:encoding>\n");
            d.push_str(&format!("      <jxltool:value>{b64}</jxltool:value>\n"));
        }
        d.push_str("     </rdf:li>\n");
    }
    d.push_str("    </rdf:Seq>\n   </jxltool:PNGText>\n  </rdf:Description>\n");
    d
}

/// Build or extend an XMP packet with the given texts.
pub fn merge_into_xmp(existing: Option<&str>, texts: &[TextChunk]) -> String {
    let desc = description(texts, existing.unwrap_or(""));
    insert_description(existing, &desc)
}

/// Add an `rdf:Description` to an XMP packet (or make a packet holding just it).
pub fn insert_description(existing: Option<&str>, desc: &str) -> String {
    if let Some(x) = existing {
        if let Some(end) = x.rfind("RDF>") {
            if let Some(open) = x[..end].rfind("</") {
                let mut s = String::with_capacity(x.len() + desc.len());
                s.push_str(&x[..open]);
                s.push_str(desc);
                s.push_str(&x[open..]);
                return s;
            }
        }
    }
    format!(
        "<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n \
         <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n{desc} </rdf:RDF>\n</x:xmpmeta>\n<?xpacket end=\"w\"?>"
    )
}

fn make_chunk(ty: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(data.len() + 12);
    v.extend_from_slice(&(data.len() as u32).to_be_bytes());
    v.extend_from_slice(ty);
    v.extend_from_slice(data);
    let mut h = crc32fast::Hasher::new();
    h.update(ty);
    h.update(data);
    v.extend_from_slice(&h.finalize().to_be_bytes());
    v
}

/// iTXt chunk with an uncompressed UTF-8 XMP packet.
pub fn xmp_itxt(xmp: &str) -> Vec<u8> {
    let mut data = Vec::with_capacity(xmp.len() + 24);
    data.extend_from_slice(XMP_KEYWORD.as_bytes());
    data.extend_from_slice(&[0, 0, 0, 0, 0]); // nul, compression flag, method, empty lang nul, empty translated nul
    data.extend_from_slice(xmp.as_bytes());
    make_chunk(b"iTXt", &data)
}

/// Rewrite the PNG so that droppable text chunks are carried in XMP.
/// Returns `None` if there is nothing to carry (the PNG can be passed through unchanged).
pub fn carry_text_into_xmp(png: &[u8]) -> Option<Vec<u8>> {
    let cs = chunks(png)?;
    let mut texts = Vec::new();
    let mut existing_xmp: Option<String> = None;
    for c in &cs {
        if matches!(&c.ty, b"tEXt" | b"zTXt" | b"iTXt") {
            if let Some(t) = parse_text(&c.ty, c.data) {
                if t.keyword == XMP_KEYWORD {
                    existing_xmp.get_or_insert(t.text);
                } else if !handled_by_cjxl(&t) {
                    texts.push(t);
                }
            }
        }
    }
    if texts.is_empty() {
        return None;
    }
    let xmp = merge_into_xmp(existing_xmp.as_deref(), &texts);
    let new_chunk = xmp_itxt(&xmp);
    let mut out = Vec::with_capacity(png.len() + new_chunk.len());
    out.extend_from_slice(&png[..8]);
    let mut inserted = false;
    for c in &cs {
        let is_text = matches!(&c.ty, b"tEXt" | b"zTXt" | b"iTXt");
        if is_text {
            if let Some(t) = parse_text(&c.ty, c.data) {
                if t.keyword == XMP_KEYWORD || !handled_by_cjxl(&t) {
                    continue; // replaced by the merged packet
                }
            }
        }
        out.extend_from_slice(c.raw);
        if &c.ty == b"IHDR" && !inserted {
            out.extend_from_slice(&new_chunk);
            inserted = true;
        }
    }
    // Anything after IEND (rare garbage) is dropped; cjxl ignores it too.
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_with(chunks_extra: &[Vec<u8>]) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        let ihdr = [0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0];
        v.extend(make_chunk(b"IHDR", &ihdr));
        for c in chunks_extra {
            v.extend_from_slice(c);
        }
        // 1x1 gray pixel, zlib stream of [0 (filter), 0x80]
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut z, &[0, 0x80]).unwrap();
        v.extend(make_chunk(b"IDAT", &z.finish().unwrap()));
        v.extend(make_chunk(b"IEND", &[]));
        v
    }

    #[test]
    fn carries_text() {
        let mut ztxt = b"Title\0\0".to_vec();
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut z, b"My <title> & more").unwrap();
        ztxt.extend(z.finish().unwrap());
        let mut itxt = b"Description\0\0\0ja\0\0".to_vec();
        itxt.extend("日本語の説明".as_bytes());
        let png = png_with(&[
            make_chunk(b"tEXt", b"parameters\0a cat, Steps: 20"),
            make_chunk(b"zTXt", &ztxt),
            make_chunk(b"iTXt", &itxt),
            make_chunk(b"tEXt", b"Raw profile type exif\0\nexif\n 0\n"),
        ]);
        assert_eq!(droppable_text(&png).len(), 3);
        let out = carry_text_into_xmp(&png).unwrap();
        let s = String::from_utf8_lossy(&out);
        assert!(s.contains("<jxltool:keyword>parameters</jxltool:keyword>"));
        assert!(s.contains("a cat, Steps: 20"));
        assert!(s.contains("My &lt;title&gt; &amp; more"));
        assert!(s.contains("日本語の説明"));
        assert!(s.contains("<dc:title>"));
        assert!(s.contains("Raw profile type exif"), "cjxl-handled chunk kept");
        assert!(droppable_text(&out).is_empty());
        // IDAT copied verbatim
        let idat_in = chunks(&png).unwrap().into_iter().find(|c| &c.ty == b"IDAT").unwrap().raw.to_vec();
        let idat_out = chunks(&out).unwrap().into_iter().find(|c| &c.ty == b"IDAT").unwrap().raw.to_vec();
        assert_eq!(idat_in, idat_out);
    }

    #[test]
    fn merges_existing_xmp() {
        let existing = "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description rdf:about=\"\"><dc:title>x</dc:title></rdf:Description></rdf:RDF></x:xmpmeta>";
        let mut itxt = format!("{XMP_KEYWORD}\0\0\0\0\0").into_bytes();
        itxt.extend(existing.as_bytes());
        let png = png_with(&[make_chunk(b"iTXt", &itxt), make_chunk(b"tEXt", b"Title\0other")]);
        let out = carry_text_into_xmp(&png).unwrap();
        let s = String::from_utf8_lossy(&out);
        assert_eq!(s.matches("<dc:title>").count(), 1, "no duplicate dc:title");
        assert_eq!(s.matches(XMP_KEYWORD).count(), 1, "single XMP chunk");
        assert!(s.contains("<jxltool:value>other</jxltool:value>"));
    }

    #[test]
    fn nothing_to_do() {
        let png = png_with(&[]);
        assert!(carry_text_into_xmp(&png).is_none());
    }

    #[test]
    fn control_chars_base64() {
        let png = png_with(&[make_chunk(b"tEXt", b"bin\0a\x01b")]);
        let s = String::from_utf8_lossy(&carry_text_into_xmp(&png).unwrap()).to_string();
        assert!(s.contains("<jxltool:encoding>base64</jxltool:encoding>"));
    }
}
