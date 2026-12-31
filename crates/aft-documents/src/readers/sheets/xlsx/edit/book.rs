use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::edit::xml::Patches;
use crate::package::{resolve, Node, Ns, Package, Tree};
use crate::{EditRefusal, Limits};

use super::preview::range;
use super::sheet::Sheet;
use super::xml::{attr, flag, one, prefix, set_attr, span, whole};
use super::{number, Rect, Result, DAMAGED};

pub(super) struct Book {
    pub tabs: Vec<Tab>,
    pub epoch: bool,
    pub names: HashMap<(Option<usize>, String), String>,
    pub styles: Vec<Style>,
    pub strings: String,
    path: String,
    calc_chain: Option<String>,
    bytes: Vec<u8>,
    tree: Tree,
}

pub(super) struct Tab {
    pub name: String,
    pub sheet: Option<Sheet>,
}

#[derive(Default)]
pub(super) struct Style {
    pub format: Option<String>,
    pub unlocked: bool,
}

impl Book {
    pub fn read(package: &mut Package<'_>) -> Result<Self> {
        let path = package
            .relationships("")?
            .one("officeDocument")?
            .unwrap_or("xl/workbook.xml")
            .to_owned();
        let bytes = package.part_bytes(&path)?;
        let tree = package.position_part(&bytes)?;
        let workbook = &*tree;
        if !workbook.is(Ns::Sheet, "workbook") {
            return Err(DAMAGED);
        }
        let epoch = one(workbook, "workbookPr")?.is_some_and(|pr| flag(pr, "date1904"));
        let rels = package.relationships(&path)?;
        let calc_chain = rels.one("calcChain")?.map(str::to_owned);
        let styles_path = rels
            .one("styles")?
            .map(str::to_owned)
            .unwrap_or(resolve(&path, "styles.xml")?);
        let strings = rels
            .one("sharedStrings")?
            .map(str::to_owned)
            .unwrap_or(resolve(&path, "sharedStrings.xml")?);
        let styles = styles(package, &styles_path)?;
        let mut tabs = Vec::new();
        let mut paths = BTreeSet::new();
        let mut seen_names = BTreeSet::new();
        for node in one(workbook, "sheets")?
            .ok_or(DAMAGED)?
            .children(Ns::Sheet, "sheet")
        {
            let name = node.required(Ns::None, "name")?.to_owned();
            let id = node.required(Ns::Rel, "id")?;
            let sheet = if let Ok(path) = rels.entry(id, "worksheet") {
                if !paths.insert(path.to_owned()) {
                    return Err(DAMAGED);
                }
                Some(Sheet::read(package, path)?)
            } else {
                rels.entry(id, "chartsheet")?;
                None
            };
            if !seen_names.insert(name.to_lowercase()) {
                return Err(DAMAGED);
            }
            tabs.push(Tab { name, sheet });
        }
        let mut names = HashMap::new();
        if let Some(node) = one(workbook, "definedNames")? {
            for name in node.children(Ns::Sheet, "definedName") {
                let scope = attr(name, "localSheetId")
                    .map(|id| id.parse::<usize>().map_err(|_| DAMAGED))
                    .transpose()?;
                let key = (scope, name.required(Ns::None, "name")?.to_lowercase());
                if scope.is_some_and(|index| index >= tabs.len())
                    || names.insert(key, name.text()).is_some()
                {
                    return Err(DAMAGED);
                }
            }
        }
        Ok(Self {
            tabs,
            epoch,
            names,
            styles,
            strings,
            path,
            calc_chain,
            bytes,
            tree,
        })
    }

    pub fn calc_on_open(
        &self,
        replacements: &mut BTreeMap<String, Vec<u8>>,
        limits: &Limits,
    ) -> Result<()> {
        let mut patches = Patches::default();
        if let Some(calc) = one(&self.tree, "calcPr")? {
            if flag(calc, "fullCalcOnLoad") {
                return Ok(());
            }
            set_attr(
                &mut patches,
                &self.bytes,
                span(&self.tree, calc)?,
                "fullCalcOnLoad",
                "1",
            )?;
        } else {
            // These workbook elements are ordered after the calculation settings.
            let after = [
                "oleSize",
                "customWorkbookViews",
                "pivotCaches",
                "smartTagPr",
                "smartTagTypes",
                "webPublishing",
                "fileRecoveryPr",
                "webPublishObjects",
                "extLst",
            ];
            let root = span(&self.tree, &self.tree)?;
            let p = prefix(&self.bytes, root)?;
            let at = self
                .tree
                .elements()
                .find(|node| node.ns == Ns::Sheet && after.contains(&node.name.as_str()))
                .map_or(Ok(root.close), |node| {
                    span(&self.tree, node).map(|child| child.start)
                })? as usize;
            patches.replace(at..at, format!("<{p}calcPr fullCalcOnLoad=\"1\"/>"));
        }
        replacements.insert(
            self.path.clone(),
            patches.apply(&self.bytes, limits.unpacked_bytes)?,
        );
        Ok(())
    }

    pub fn remove_chain(
        &self,
        package: &mut Package<'_>,
        replacements: &mut BTreeMap<String, Vec<u8>>,
        limits: &Limits,
    ) -> Result<BTreeSet<String>> {
        let mut remove = BTreeSet::new();
        let conventional = resolve(&self.path, "calcChain.xml")?;
        if let Some(chain) = &self.calc_chain {
            remove.insert(chain.clone());
            let rels = super::super::metadata::relationship_path(&self.path);
            remove_elements(package, replacements, limits, &rels, |node| {
                node.is(Ns::PackageRels, "Relationship")
                    && attr(node, "Type").is_some_and(|uri| uri.ends_with("/calcChain"))
            })?;
        }
        if package.has(&conventional) {
            remove.insert(conventional);
        }
        if !remove.is_empty() {
            remove_elements(
                package,
                replacements,
                limits,
                "[Content_Types].xml",
                |node| {
                    node.is(Ns::ContentTypes, "Override")
                        && attr(node, "PartName")
                            .and_then(|part| resolve("", part).ok())
                            .is_some_and(|part| remove.contains(&part))
                },
            )?;
        }
        Ok(remove)
    }
}

fn remove_elements(
    package: &mut Package<'_>,
    replacements: &mut BTreeMap<String, Vec<u8>>,
    limits: &Limits,
    path: &str,
    remove: impl Fn(&Node) -> bool,
) -> Result<()> {
    let bytes = package.part_bytes(path)?;
    let tree = package.position_part(&bytes)?;
    let mut patches = Patches::default();
    let mut changed = false;
    for node in tree.elements().filter(|node| remove(node)) {
        patches.replace(whole(span(&tree, node)?), String::new());
        changed = true;
    }
    if changed {
        replacements.insert(path.into(), patches.apply(&bytes, limits.unpacked_bytes)?);
    }
    Ok(())
}

fn styles(package: &mut Package<'_>, path: &str) -> Result<Vec<Style>> {
    if !package.has(path) {
        return Ok(vec![Style::default()]);
    }
    let tree = package.xml(path)?;
    if !tree.is(Ns::Sheet, "styleSheet") {
        return Err(DAMAGED);
    }
    let mut codes = BTreeMap::new();
    if let Some(formats) = one(&tree, "numFmts")? {
        for format in formats.children(Ns::Sheet, "numFmt") {
            let id = format
                .required(Ns::None, "numFmtId")?
                .parse::<u32>()
                .map_err(|_| DAMAGED)?;
            if codes
                .insert(id, format.required(Ns::None, "formatCode")?)
                .is_some()
            {
                return Err(DAMAGED);
            }
        }
    }
    let mut values = Vec::new();
    let base: Vec<_> = one(&tree, "cellStyleXfs")?
        .into_iter()
        .flat_map(|styles| styles.children(Ns::Sheet, "xf"))
        .collect();
    if let Some(formats) = one(&tree, "cellXfs")? {
        for xf in formats.children(Ns::Sheet, "xf") {
            let id = attr(xf, "numFmtId").map_or(Ok(0), |id| id.parse().map_err(|_| DAMAGED))?;
            let inherited = attr(xf, "xfId")
                .and_then(|id| id.parse::<usize>().ok())
                .and_then(|id| base.get(id).copied());
            let direct = if attr(xf, "applyProtection") == Some("0")
                || attr(xf, "applyProtection") == Some("false")
            {
                None
            } else {
                one(xf, "protection")?
            };
            let protection = direct.or(inherited
                .map(|base| one(base, "protection"))
                .transpose()?
                .flatten());
            values.push(Style {
                format: codes
                    .get(&id)
                    .copied()
                    .or_else(|| number::builtin(id))
                    .map(str::to_owned),
                unlocked: protection
                    .is_some_and(|pr| matches!(attr(pr, "locked"), Some("0" | "false"))),
            });
        }
    }
    if values.is_empty() {
        values.push(Style::default());
    }
    Ok(values)
}

pub(super) struct Table {
    pub path: String,
    pub name: String,
    pub rect: Rect,
    pub columns: Vec<String>,
    pub header: u32,
    pub total: u32,
    pub totals: Vec<Total>,
}

pub(super) enum Total {
    None,
    Label,
    Formula,
}

impl Table {
    pub fn read(package: &mut Package<'_>, path: &str) -> Result<Self> {
        let tree = package.xml(path)?;
        if !tree.is(Ns::Sheet, "table") {
            return Err(DAMAGED);
        }
        let rect = range(tree.required(Ns::None, "ref")?).ok_or(DAMAGED)?;
        let name = tree.required(Ns::None, "displayName")?.to_owned();
        let header = attr(&tree, "headerRowCount")
            .map_or(Ok(1), |value| value.parse::<u32>().map_err(|_| DAMAGED))?;
        let total = attr(&tree, "totalsRowCount")
            .map_or(Ok(0), |value| value.parse::<u32>().map_err(|_| DAMAGED))?;
        let mut columns = Vec::new();
        let mut totals = Vec::new();
        for column in one(&tree, "tableColumns")?
            .ok_or(DAMAGED)?
            .children(Ns::Sheet, "tableColumn")
        {
            columns.push(column.required(Ns::None, "name")?.to_owned());
            totals.push(
                if column.child(Ns::Sheet, "totalsRowFormula").is_some()
                    || attr(column, "totalsRowFunction").is_some_and(|function| function != "none")
                {
                    Total::Formula
                } else if attr(column, "totalsRowLabel").is_some() {
                    Total::Label
                } else {
                    Total::None
                },
            );
        }
        if columns.len() != (rect.1 .1 - rect.0 .1 + 1) as usize
            || header.saturating_add(total) > rect.1 .0 - rect.0 .0 + 1
        {
            return Err(DAMAGED);
        }
        Ok(Self {
            path: path.into(),
            name,
            rect,
            columns,
            header,
            total,
            totals,
        })
    }

    pub fn rewrite(
        &self,
        package: &mut Package<'_>,
        last: Option<u32>,
        labels: &BTreeMap<usize, String>,
        limit: u64,
    ) -> Result<Vec<u8>> {
        if last.is_some() && self.total > 0 {
            return Err(EditRefusal::SheetTableTotal);
        }
        let bytes = package.part_bytes(&self.path)?;
        let tree = package.position_part(&bytes)?;
        let mut patches = Patches::default();
        if let Some(last) = last {
            let new = super::preview::range_text(self.rect.0, (last, self.rect.1 .1));
            set_attr(&mut patches, &bytes, span(&tree, &tree)?, "ref", &new)?;
            if let Some(filter) = one(&tree, "autoFilter")? {
                let (start, end) = range(filter.required(Ns::None, "ref")?).ok_or(DAMAGED)?;
                if end.0 != self.rect.1 .0 {
                    return Err(DAMAGED);
                }
                let new = super::preview::range_text(start, (last, end.1));
                set_attr(&mut patches, &bytes, span(&tree, filter)?, "ref", &new)?;
            }
        }
        for (index, column) in one(&tree, "tableColumns")?
            .ok_or(DAMAGED)?
            .children(Ns::Sheet, "tableColumn")
            .enumerate()
        {
            if let Some(label) = labels.get(&index) {
                set_attr(
                    &mut patches,
                    &bytes,
                    span(&tree, column)?,
                    "totalsRowLabel",
                    label,
                )?;
            }
        }
        patches.apply(&bytes, limit)
    }
}
