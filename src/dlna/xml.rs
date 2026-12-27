//! The little XML that UPnP needs.

pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Not allowed in XML in any form
            c if c < ' ' && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let known = rest.find(';').filter(|e| *e <= 10).and_then(|e| {
            let c = match &rest[1..e] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                n => char::from_u32(match n.strip_prefix("#x").or(n.strip_prefix("#X")) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => n.strip_prefix('#')?.parse().ok()?,
                })?,
            };
            Some((c, e + 1))
        });
        match known {
            Some((c, n)) => {
                out.push(c);
                rest = &rest[n..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Start tags with this name, whatever their prefix: the attributes and what follows the tag. The
/// last value is `true` for `<a/>`.
fn tags<'a>(xml: &'a str, name: &'a str) -> impl Iterator<Item = (&'a str, &'a str, bool)> {
    let mut rest = xml;
    std::iter::from_fn(move || loop {
        rest = &rest[rest.find('<')? + 1..];
        let end = rest.find('>')?;
        let (tag, after) = (&rest[..end], &rest[end + 1..]);
        let empty = tag.ends_with('/');
        let tag = tag.trim_end_matches('/');
        let full = tag.split(|c: char| c.is_ascii_whitespace()).next().unwrap_or("");
        if full.rsplit(':').next() == Some(name) && !full.starts_with(['/', '?', '!']) {
            rest = after;
            return Some((&tag[full.len()..], after, empty));
        }
    })
}

/// The text of the first element with this name.
pub fn text(xml: &str, name: &str) -> Option<String> {
    let (_, after, empty) = tags(xml, name).next()?;
    if empty {
        return Some(String::new());
    }
    let mut at = 0;
    let end = loop {
        let i = at + after[at..].find("</")?;
        let close = after[i + 2..].split('>').next()?.trim();
        if close.rsplit(':').next() == Some(name) {
            break i;
        }
        at = i + 2;
    };
    let inner = after[..end].trim();
    match inner.strip_prefix("<![CDATA[").and_then(|s| s.strip_suffix("]]>")) {
        Some(plain) => Some(plain.to_string()),
        None => Some(unescape(inner)),
    }
}

/// The texts of all elements with this name, each with the value of an attribute.
pub fn texts(xml: &str, name: &str, key: &str) -> Vec<(String, String)> {
    let all = tags(xml, name).filter(|(.., empty)| !empty).take(16);
    all.filter_map(|(attributes, after, _)| {
        let value = unescape(after[..after.find('<')?].trim());
        let profile = attributes.split_ascii_whitespace().filter_map(|a| a.split_once('=')).find(|(k, _)| k.rsplit(':').next() == Some(key));
        Some((value, profile.map_or(String::new(), |(_, v)| v.trim_matches(['"', '\'']).to_string())))
    })
    .collect()
}

/// An attribute of the first element with this name that has it.
pub fn attribute(xml: &str, name: &str, key: &str) -> Option<String> {
    tags(xml, name).find_map(|(attributes, ..)| {
        let mut rest = attributes;
        while let Some(eq) = rest.find('=') {
            let found = rest[..eq].trim() == key;
            rest = rest[eq + 1..].trim_start();
            let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
            let end = rest[1..].find(quote)? + 1;
            if found {
                return Some(unescape(&rest[1..end]));
            }
            rest = &rest[end + 1..];
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_out_as_they_went_in() {
        let url = "http://10.0.0.2/a?b=1&c=<'\">歌";
        let didl = format!("<item><dc:title>{}</dc:title><res duration='0:03:04' size=\"1\">{}</res></item>", escape("A & B"), escape(url));
        let soap = format!("<?xml version=\"1.0\"?><s:Envelope><s:Body><u:Set xmlns:u=\"x\"><URI>{}</URI><Meta>{}</Meta><Empty/></u:Set></s:Body></s:Envelope>", escape(url), escape(&didl));
        assert_eq!(text(&soap, "URI").as_deref(), Some(url));
        let meta = text(&soap, "Meta").unwrap();
        assert_eq!(meta, didl);
        assert_eq!(text(&meta, "title").as_deref(), Some("A & B"));
        assert_eq!(text(&meta, "res").as_deref(), Some(url));
        assert_eq!(attribute(&meta, "res", "duration").as_deref(), Some("0:03:04"));
        assert_eq!((text(&soap, "Empty").as_deref(), text(&soap, "Other")), (Some(""), None));
        assert_eq!(text("<a><![CDATA[1 < 2]]></a>", "a").as_deref(), Some("1 < 2"));
        assert_eq!(unescape("&#x6b4c;&#33; & &nope; &"), "歌! & &nope; &");
        for n in 0..soap.len() {
            if let Some(part) = soap.get(..n) {
                let _ = (text(part, "Meta"), attribute(part, "Set", "u"));
            }
        }
    }
}
