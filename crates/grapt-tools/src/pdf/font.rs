use super::cmap::CMap;
use super::filters::take_budget;
use super::objects::Document;
use super::syntax::{Dict, Value};
use super::widths::{Advance, Widths};
use super::PdfError;
use std::cell::Cell;
use std::collections::BTreeMap;

#[derive(Default, Clone, Copy)]
enum Base {
    #[default]
    Unknown,
    Standard,
    WinAnsi,
    MacRoman,
    PdfDoc,
}

#[derive(Default)]
pub(super) struct Encoding {
    base: Base,
    pub name: String,
    composite: bool,
    differences: BTreeMap<u8, String>,
    map: CMap,
    widths: Widths,
}

impl Encoding {
    pub fn new(
        doc: &Document<'_>,
        font: &Dict,
        map: Option<&[u8]>,
        budget: &Cell<usize>,
    ) -> Result<Self, PdfError> {
        let composite = match font.get(b"Subtype".as_slice()).and_then(Value::name) {
            Some(b"Type0") => true,
            Some(b"Type1" | b"TrueType" | b"MMType1" | b"Type3") => false,
            _ => return Err(PdfError::Unsupported("font subtype")),
        };
        // PDF names may contain escaped control bytes. Limit diagnostics to
        // a short printable identifier even for adversarial font dictionaries.
        let name = font
            .get(b"BaseFont".as_slice())
            .or_else(|| font.get(b"Name".as_slice()))
            .and_then(Value::name)
            .filter(|name| !name.is_empty())
            .unwrap_or(b"unnamed");
        let mut result = Self {
            name: name
                .iter()
                .take(64)
                .map(|&b| {
                    if b.is_ascii_graphic() {
                        char::from(b)
                    } else {
                        '?'
                    }
                })
                .collect(),
            composite,
            ..Self::default()
        };
        // Simple fonts use an encoding dictionary. A composite font may
        // instead reference a CMap stream, whose dictionary has a different role.
        let resolved;
        let (encoding, stream) = match font.get(b"Encoding".as_slice()) {
            Some(Value::Ref(id)) => {
                resolved = doc.object(*id)?;
                (Some(&resolved.value), resolved.stream.is_some())
            }
            value => (value, false),
        };
        match encoding {
            None | Some(Value::Name(_) | Value::Null) => {}
            Some(Value::Dict(_)) if composite == stream => {}
            _ => return Err(PdfError::Unsupported("font encoding")),
        }
        if let Some(bytes) = map {
            result.map = CMap::read(bytes, budget)?;
        }
        if composite {
            // Only Identity maps guarantee that a character code is a CID.
            if matches!(
                encoding.and_then(Value::name),
                Some(b"Identity-H" | b"Identity-V")
            ) {
                result.widths = Widths::identity(doc, font, budget)?;
            }
            return Ok(result);
        }
        let base = match encoding {
            Some(Value::Dict(dict)) => {
                if let Some(value) = dict.get(b"Differences".as_slice()) {
                    doc.with_array(value, |items| result.apply_differences(items, budget))?;
                }
                let base = dict.get(b"BaseEncoding".as_slice());
                if matches!(base, None | Some(Value::Null)) && result.differences.is_empty() {
                    return Err(PdfError::Unsupported("font encoding"));
                }
                base
            }
            value => value,
        };
        result.base = match base {
            Some(Value::Name(name)) if name == b"MacRomanEncoding" => Base::MacRoman,
            Some(Value::Name(name)) if name == b"WinAnsiEncoding" => Base::WinAnsi,
            Some(Value::Name(name)) if name == b"PDFDocEncoding" => Base::PdfDoc,
            Some(Value::Name(name)) if name == b"StandardEncoding" => Base::Standard,
            // Differences override individual codes in the font's built-in encoding.
            None | Some(Value::Null) if standard_encoding(doc, font)? => Base::Standard,
            None | Some(Value::Null) => Base::Unknown,
            Some(Value::Name(_)) if !result.map.is_empty() => Base::Unknown,
            _ => return Err(PdfError::Unsupported("font encoding")),
        };
        result.widths = Widths::simple(doc, font, budget)?;
        Ok(result)
    }

    pub fn space_width(&self) -> Option<f64> {
        if self.composite {
            return None;
        }
        self.widths.get(32).filter(|&w| w > 0.0)
    }

    fn apply_differences(&mut self, items: &[Value], budget: &Cell<usize>) -> Result<(), PdfError> {
        let mut next = None;
        for item in items {
            if let Some(index) = item.as_uint() {
                next = u8::try_from(index).ok();
            } else if let (Some(code), Some(name)) = (next, item.name()) {
                let text = glyph(name).unwrap_or_else(|| "�".into());
                take_budget(
                    budget,
                    32 + text.len(),
                    PdfError::StructureLimit("font mappings"),
                )?;
                self.differences.insert(code, text);
                next = code.checked_add(1);
            }
        }
        Ok(())
    }

    pub fn show(
        &self,
        mut bytes: &[u8],
        out: &mut String,
        limit: usize,
    ) -> Result<Advance, PdfError> {
        let mut advance = Advance::default();
        while !bytes.is_empty() {
            let (width, mapped) = self.map.lookup(bytes, self.composite);
            if let Some(text) =
                mapped.or_else(|| self.differences.get(&bytes[0]).map(String::as_str))
            {
                out.extend(text.chars().map(printable));
            } else {
                out.push(printable(character(bytes[0], self.base)));
            }
            if out.len() > limit {
                return Err(PdfError::StructureLimit("extracted text"));
            }
            self.widths.measure(&bytes[..width], &mut advance)?;
            bytes = &bytes[width..];
        }
        Ok(advance)
    }
}

fn standard_encoding(doc: &Document<'_>, font: &Dict) -> Result<bool, PdfError> {
    if !font
        .get(b"BaseFont".as_slice())
        .and_then(Value::name)
        .is_some_and(standard_font)
    {
        return Ok(false);
    }
    match font.get(b"FontDescriptor".as_slice()) {
        None | Some(Value::Null) => Ok(true),
        Some(value) => doc.with_dict(value, |descriptor| {
            let flags = match descriptor.get(b"Flags".as_slice()) {
                None | Some(Value::Null) => Some(0),
                Some(Value::Ref(id)) => doc.object(*id)?.value.as_uint(),
                Some(value) => value.as_uint(),
            };
            let Some(flags) = flags else {
                return Ok(false);
            };
            let embedded = [b"FontFile".as_slice(), b"FontFile2", b"FontFile3"]
                .iter()
                .any(|key| !matches!(descriptor.get(*key), None | Some(Value::Null)));
            // An embedded program may supply its own symbolic encoding.
            Ok(flags & 4 == 0 && (!embedded || flags & 32 != 0))
        }),
    }
}

fn standard_font(name: &[u8]) -> bool {
    matches!(
        name,
        b"Courier"
            | b"Courier-Bold"
            | b"Courier-Oblique"
            | b"Courier-BoldOblique"
            | b"Helvetica"
            | b"Helvetica-Bold"
            | b"Helvetica-Oblique"
            | b"Helvetica-BoldOblique"
            | b"Times-Roman"
            | b"Times-Bold"
            | b"Times-Italic"
            | b"Times-BoldItalic"
    )
}

fn printable(c: char) -> char {
    if c.is_control() && !matches!(c, '\n' | '\r' | '\t') {
        '�'
    } else {
        c
    }
}

fn table(chars: &str, index: u8) -> char {
    chars.chars().nth(usize::from(index)).unwrap_or('�')
}

const MAC_ROMAN: &str = concat!(
    "ÄÅÇÉÑÖÜáàâäãåçéè",
    "êëíìîïñóòôöõúùûü",
    "†°¢£§•¶ß®©™´¨≠ÆØ",
    "∞±≤≥¥µ∂∑∏π∫ªºΩæø",
    "¿¡¬√ƒ≈∆«»… ÀÃÕŒœ",
    "–—“”‘’÷◊ÿŸ⁄€‹›ﬁﬂ",
    "‡·‚„‰ÂÊÁËÈÍÎÏÌÓÔ",
    "ÒÚÛÙıˆ˜¯˘˙˚¸˝˛ˇ"
);

fn character(byte: u8, encoding: Base) -> char {
    const WIN_ANSI_PUNCTUATION: [char; 32] = [
        '€', '•', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '•', 'Ž', '•', '•', '‘',
        '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '•', 'ž', 'Ÿ',
    ];
    match (encoding, byte) {
        (Base::Unknown, _) => '�',
        (Base::Standard, b'\'') => '’',
        (Base::Standard, b'`') => '‘',
        (Base::Standard, 161..=251) => standard_high_character(byte),
        (Base::MacRoman, 128..=255) => table(MAC_ROMAN, byte - 128),
        (Base::PdfDoc, 24..=31) => table("˘ˇˆ˙˝˛˚˜", byte - 24),
        (Base::PdfDoc, 128..=160) => table("•†‡…—–ƒ⁄‹›−‰„“”‘’‚™ﬁﬂŁŒŠŸŽıłœšž�€", byte - 128),
        (Base::PdfDoc, 161..=255) => char::from(byte),
        (Base::WinAnsi, 127) => '•',
        (Base::WinAnsi, 128..=159) => WIN_ANSI_PUNCTUATION[usize::from(byte - 128)],
        (_, b'\t' | b'\n' | b'\r' | b' '..=b'~') | (Base::WinAnsi, 160..=255) => char::from(byte),
        _ => '�',
    }
}

// PDF Reference 1.6 Appendix D.1, StandardEncoding assignments above ASCII.
fn standard_high_character(byte: u8) -> char {
    match byte {
        161 => '¡',
        162 => '¢',
        163 => '£',
        164 => '⁄',
        165 => '¥',
        166 => 'ƒ',
        167 => '§',
        168 => '¤',
        169 => '\'',
        170 => '“',
        171 => '«',
        172 => '‹',
        173 => '›',
        174 => 'ﬁ',
        175 => 'ﬂ',
        177 => '–',
        178 => '†',
        179 => '‡',
        180 => '·',
        182 => '¶',
        183 => '•',
        184 => '‚',
        185 => '„',
        186 => '”',
        187 => '»',
        188 => '…',
        189 => '‰',
        191 => '¿',
        193 => '`',
        194 => '´',
        195 => 'ˆ',
        196 => '˜',
        197 => '¯',
        198 => '˘',
        199 => '˙',
        200 => '¨',
        202 => '˚',
        203 => '¸',
        205 => '˝',
        206 => '˛',
        207 => 'ˇ',
        208 => '—',
        225 => 'Æ',
        227 => 'ª',
        232 => 'Ł',
        233 => 'Ø',
        234 => 'Œ',
        235 => 'º',
        241 => 'æ',
        245 => 'ı',
        248 => 'ł',
        249 => 'ø',
        250 => 'œ',
        251 => 'ß',
        _ => '�',
    }
}

// Adobe glyph naming conventions. Suffixes describe alternate forms and
// underscore-separated names compose a sequence of glyphs.
fn glyph(name: &[u8]) -> Option<String> {
    if name.len() > 128 {
        return None;
    }
    let name = std::str::from_utf8(name).ok()?.split('.').next()?;
    let mut result = String::new();
    for part in name.split('_') {
        if let Some(hex) = part
            .strip_prefix("uni")
            .filter(|s| !s.is_empty() && s.len().is_multiple_of(4) && s.is_ascii())
        {
            let units = hex
                .as_bytes()
                .chunks_exact(4)
                .map(|group| u16::from_str_radix(std::str::from_utf8(group).ok()?, 16).ok())
                .collect::<Option<Vec<_>>>()?;
            result.push_str(&String::from_utf16_lossy(&units));
        } else if let Some(hex) = part
            .strip_prefix('u')
            .filter(|s| (4..=6).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            result.push(char::from_u32(u32::from_str_radix(hex, 16).ok()?)?);
        } else if part.len() == 1 && part.as_bytes()[0].is_ascii_alphanumeric() {
            result.push_str(part);
        } else {
            result.push(named(part)?);
        }
    }
    Some(result)
}

fn named(name: &str) -> Option<char> {
    // The same names distinguish upper and lower case by initial.
    const GREEK: &str = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega";
    if let Some(i) = GREEK
        .split_ascii_whitespace()
        .position(|s| s.eq_ignore_ascii_case(name))
    {
        return if name.starts_with(|c: char| c.is_ascii_uppercase()) {
            "ΑΒΓ∆ΕΖΗΘΙΚΛΜΝΞΟΠΡΣΤΥΦΧΨΩ".chars().nth(i)
        } else {
            "αβγδεζηθικλµνξοπρστυφχψω".chars().nth(i)
        };
    }
    const GROUPS: &[(&str, &str)] = &[
        ("space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright asterisk plus comma hyphen period slash"," !\"#$%&'()*+,-./"),
        ("zero one two three four five six seven eight nine colon semicolon less equal greater question at","0123456789:;<=>?@"),
        ("bracketleft backslash bracketright asciicircum underscore grave braceleft bar braceright asciitilde","[\\]^_`{|}~"),
        ("nonbreakingspace exclamdown cent sterling currency yen brokenbar section dieresis copyright ordfeminine guillemotleft logicalnot registered macron"," ¡¢£¤¥¦§¨©ª«¬®¯"),
        ("degree plusminus twosuperior threesuperior acute mu paragraph periodcentered cedilla onesuperior ordmasculine guillemotright onequarter onehalf threequarters questiondown","°±²³´µ¶·¸¹º»¼½¾¿"),
        ("Agrave Aacute Acircumflex Atilde Adieresis Aring AE Ccedilla Egrave Eacute Ecircumflex Edieresis Igrave Iacute Icircumflex Idieresis","ÀÁÂÃÄÅÆÇÈÉÊËÌÍÎÏ"),
        ("Eth Ntilde Ograve Oacute Ocircumflex Otilde Odieresis multiply Oslash Ugrave Uacute Ucircumflex Udieresis Yacute Thorn germandbls","ÐÑÒÓÔÕÖ×ØÙÚÛÜÝÞß"),
        ("agrave aacute acircumflex atilde adieresis aring ae ccedilla egrave eacute ecircumflex edieresis igrave iacute icircumflex idieresis","àáâãäåæçèéêëìíîï"),
        ("eth ntilde ograve oacute ocircumflex otilde odieresis divide oslash ugrave uacute ucircumflex udieresis yacute thorn ydieresis","ðñòóôõö÷øùúûüýþÿ"),
        ("Euro bullet quotesinglbase florin quotedblbase ellipsis dagger daggerdbl circumflex perthousand Scaron guilsinglleft OE Zcaron","€•‚ƒ„…†‡ˆ‰Š‹ŒŽ"),
        ("quoteleft quoteright quotedblleft quotedblright endash emdash tilde trademark scaron guilsinglright oe zcaron Ydieresis","‘’“”–—˜™š›œžŸ"),
        ("ff fi fl ffi ffl dotlessi Lslash lslash fraction breve dotaccent ring hungarumlaut ogonek caron minus","ﬀﬁﬂﬃﬄıŁł⁄˘˙˚˝˛ˇ−"),
        ("mugreek sigma1 theta1 phi1 omega1 Upsilon1","μςϑϕϖϒ"),
        ("Amacron amacron Abreve abreve Aogonek aogonek Cacute cacute Ccircumflex ccircumflex Cdotaccent cdotaccent Ccaron ccaron Dcaron dcaron","ĀāĂăĄąĆćĈĉĊċČčĎď"),
        ("Dcroat dcroat Emacron emacron Ebreve ebreve Edotaccent edotaccent Eogonek eogonek Ecaron ecaron Gcircumflex gcircumflex Gbreve gbreve","ĐđĒēĔĕĖėĘęĚěĜĝĞğ"),
        ("Gdotaccent gdotaccent Gcommaaccent gcommaaccent Hcircumflex hcircumflex Hbar hbar Itilde itilde Imacron imacron Ibreve ibreve Iogonek iogonek","ĠġĢģĤĥĦħĨĩĪīĬĭĮį"),
        ("Idotaccent dotlessi IJ ij Jcircumflex jcircumflex Kcommaaccent kcommaaccent kgreenlandic Lacute lacute Lcommaaccent lcommaaccent Lcaron lcaron Ldot","İıĲĳĴĵĶķĸĹĺĻļĽľĿ"),
        ("ldot Lslash lslash Nacute nacute Ncommaaccent ncommaaccent Ncaron ncaron napostrophe Eng eng Omacron omacron Obreve obreve","ŀŁłŃńŅņŇňŉŊŋŌōŎŏ"),
        ("Ohungarumlaut ohungarumlaut OE oe Racute racute Rcommaaccent rcommaaccent Rcaron rcaron Sacute sacute Scircumflex scircumflex Scedilla scedilla","ŐőŒœŔŕŖŗŘřŚśŜŝŞş"),
        ("Scaron scaron Tcommaaccent tcommaaccent Tcaron tcaron Tbar tbar Utilde utilde Umacron umacron Ubreve ubreve Uring uring","ŠšŢţŤťŦŧŨũŪūŬŭŮů"),
        ("Uhungarumlaut uhungarumlaut Uogonek uogonek Wcircumflex wcircumflex Ycircumflex ycircumflex Ydieresis Zacute zacute Zdotaccent zdotaccent Zcaron zcaron longs","ŰűŲųŴŵŶŷŸŹźŻżŽžſ"),
        ("Omegagreek Deltagreek partialdiff summation product integral infinity radical lessequal greaterequal notequal approxequal lozenge apple","ΩΔ∂∑∏∫∞√≤≥≠≈◊"),
        ("arrowleft arrowup arrowright arrowdown arrowboth universal existential emptyset element notelement intersection union logicaland logicalor therefore proportional","←↑→↓↔∀∃∅∈∉∩∪∧∨∴∝"),
    ];
    GROUPS.iter().find_map(|(names, chars)| {
        let index = names.split_ascii_whitespace().position(|s| s == name)?;
        chars.chars().nth(index)
    })
}
