//! `orion/parity/tier2/kinds.json`: the rule kinds each reference binary
//! generates per Orion language, with Gazelle's `KindInfo` attribute sets,
//! derived from each reference's source at its pinned commit by
//! `orion/parity/tier2/kinds/gen.sh`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KindsTable {
    pub version: u32,
    pub generated_by: String,
    /// Reference binary (`gazelle`, `aspect_gazelle`) to Orion language to kinds.
    pub references: BTreeMap<String, BTreeMap<String, LanguageKinds>>,
    /// Languages a binary has but the table leaves out, with the reason.
    #[serde(default)]
    pub skipped: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LanguageKinds {
    /// The language's name inside the binary, such as `py` or `starlark`.
    pub binary_language: String,
    pub source: serde_json::Value,
    pub kinds: BTreeMap<String, KindInfo>,
}

/// Gazelle's `rule.KindInfo`, as sorted attribute lists.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct KindInfo {
    pub match_any: bool,
    pub match_attrs: Vec<String>,
    pub non_empty: Vec<String>,
    pub substitute: Vec<String>,
    pub mergeable: Vec<String>,
    pub resolve: Vec<String>,
}

/// The reference binary that settles cases of corpus reference `reference`.
pub fn binary_of(reference: &str) -> Result<&'static str> {
    Ok(match reference {
        "gazelle-v2" => "gazelle",
        "aspect-gazelle" => "aspect_gazelle",
        other => bail!("no reference binary settles {other:?} cases"),
    })
}

impl KindsTable {
    pub fn load(path: &Path) -> Result<KindsTable> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let table: KindsTable =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if table.version != 1 {
            bail!("{}: unsupported version {}", path.display(), table.version);
        }
        Ok(table)
    }

    /// The kinds `reference` generates for `languages`. A kind two languages
    /// define takes the information of the one listed last, as Gazelle's kind
    /// table does.
    pub fn generated(
        &self,
        reference: &str,
        languages: &[String],
    ) -> Result<BTreeMap<String, KindInfo>> {
        let binary = binary_of(reference)?;
        let Some(langs) = self.references.get(binary) else {
            bail!("kinds.json has no reference {binary:?}");
        };
        let mut out = BTreeMap::new();
        for lang in languages {
            let Some(l) = langs.get(lang) else {
                bail!("kinds.json has no language {lang:?} for {binary}");
            };
            for (kind, info) in &l.kinds {
                out.insert(kind.clone(), info.clone());
            }
        }
        Ok(out)
    }
}
