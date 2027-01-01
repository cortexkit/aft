use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Clone, Copy)]
pub(in crate::readers::sheets::xlsx::edit) struct Function {
    pub name: &'static str,
    pub prefix: &'static str,
    counts: &'static str,
}

impl Function {
    pub fn permits(self, count: usize) -> bool {
        self.counts == "*" || self.counts.split(',').any(|group| {
            if let Some((start, end)) = group.split_once('-') {
                matches!((start.parse::<usize>(), end.parse::<usize>()), (Ok(start), Ok(end)) if (start..=end).contains(&count))
            } else {
                group.parse().ok() == Some(count)
            }
        })
    }
}

pub(in crate::readers::sheets::xlsx::edit) fn lookup(name: &str) -> Option<Function> {
    static FUNCTIONS: OnceLock<HashMap<&'static str, Function>> = OnceLock::new();
    FUNCTIONS
        .get_or_init(|| {
            include_str!("functions.txt")
                .lines()
                .filter(|line| !line.starts_with('#'))
                .filter_map(|line| {
                    let mut fields = line.split_ascii_whitespace();
                    let name = fields.next()?;
                    let prefix = fields.next()?;
                    let counts = fields.next()?;
                    Some((
                        name,
                        Function {
                            name,
                            prefix: if prefix == "-" { "" } else { prefix },
                            counts,
                        },
                    ))
                })
                .collect()
        })
        .get(name)
        .copied()
}

pub(in crate::readers::sheets::xlsx::edit) fn without_prefix(name: &str) -> &str {
    name.strip_prefix("_XLFN._XLWS.")
        .or_else(|| name.strip_prefix("_XLFN."))
        .unwrap_or(name)
}

pub(super) fn translation(name: &str) -> Option<&'static str> {
    Some(match name {
        "SUMME" | "SOMME" | "SUMA" | "TOPLA" => "SUM",
        "MITTELWERT" | "MOYENNE" | "PROMEDIO" | "ORTALAMA" => "AVERAGE",
        "WENN" | "SI" | "EĞER" => "IF",
        "ANZAHL" | "NB" | "CONTAR" | "SAY" => "COUNT",
        "ZÄHLENWENN" | "NB.SI" | "CONTAR.SI" | "EĞERSAY" => "COUNTIF",
        "SUMMEWENN" | "SOMME.SI" | "SUMAR.SI" | "ETOPLA" => "SUMIF",
        "SVERWEIS" | "RECHERCHEV" | "BUSCARV" | "DÜŞEYARA" => "VLOOKUP",
        "RUNDEN" | "ARRONDI" | "REDONDEAR" | "YUVARLA" => "ROUND",
        "MİN" => "MIN",
        "MAK" => "MAX",
        "HEUTE" | "AUJOURDHUI" | "HOY" | "BUGÜN" => "TODAY",
        "DATUM" | "FECHA" | "TARİH" | "TARIH" => "DATE",
        "UND" | "ET" | "Y" | "VE" => "AND",
        "ODER" | "OU" | "O" | "YADA" => "OR",
        _ => return None,
    })
}
