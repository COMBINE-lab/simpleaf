use crate::utils::af_utils::{extract_geometry, parse_resource_json_file, validate_geometry};
use crate::utils::constants::*;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::Read;
use std::path::Path;
use strum::EnumIter;
use strum::IntoEnumIterator;

pub(crate) type CustomChemistryMap = HashMap<String, CustomChemistry>;

static GEOMETRY_KEY: &str = "geometry";
static EXPECTED_ORI_KEY: &str = "expected_ori";

pub(crate) static LOCAL_PL_PATH_KEY: &str = "plist_name";
pub(crate) static REMOTE_PL_URL_KEY: &str = "remote_url";

pub trait QueryInRegistry {
    fn registry_key(&self) -> &str;
}

/// Represents the expected orientation for a chemistry; the
/// orientation in which the fragment is expected to map.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, EnumIter)]
pub enum ExpectedOri {
    #[serde(rename = "fw")]
    Forward,
    #[serde(rename = "rc")]
    Reverse,
    #[serde(rename = "both")]
    Both,
}

impl std::fmt::Display for ExpectedOri {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl ExpectedOri {
    pub fn default() -> ExpectedOri {
        ExpectedOri::Both
    }

    /// convert an `ExpectedOri` to a string
    pub fn as_str(&self) -> &str {
        match self {
            ExpectedOri::Forward => "fw",
            ExpectedOri::Reverse => "rc",
            ExpectedOri::Both => "both",
        }
    }

    // construct the `ExpectedOri` from a str
    pub fn from_str(s: &str) -> Result<ExpectedOri> {
        match s {
            "fw" => Ok(ExpectedOri::Forward),
            "rc" => Ok(ExpectedOri::Reverse),
            "both" => Ok(ExpectedOri::Both),
            _ => Err(anyhow!("Invalid expected_ori value: {}", s)),
        }
    }

    /// Return a vector of all of the string representations of
    /// ExpectedOris
    pub fn all_to_str() -> Vec<String> {
        ExpectedOri::iter()
            .map(|v| v.to_string())
            .collect::<Vec<String>>()
    }
}

/// Target organism for probe set selection in Flex protocols.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum Organism {
    #[serde(rename = "human")]
    Human,
    #[serde(rename = "mouse")]
    Mouse,
    #[serde(untagged)]
    Other(String),
}

impl std::str::FromStr for Organism {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_lowercase().as_str() {
            "human" => Organism::Human,
            "mouse" => Organism::Mouse,
            other => Organism::Other(other.to_string()),
        })
    }
}

impl fmt::Display for Organism {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Organism::Human => write!(f, "human"),
            Organism::Mouse => write!(f, "mouse"),
            Organism::Other(s) => write!(f, "{}", s),
        }
    }
}

impl clap::ValueEnum for Organism {
    fn value_variants<'a>() -> &'a [Self] {
        &[Organism::Human, Organism::Mouse]
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        match self {
            Organism::Human => Some(clap::builder::PossibleValue::new("human")),
            Organism::Mouse => Some(clap::builder::PossibleValue::new("mouse")),
            Organism::Other(_) => None,
        }
    }
}

/// Protocol type — distinguishes standard scRNA from Flex, ATAC, etc.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub enum ProtocolType {
    /// Standard single-cell RNA-seq (10x Chromium, etc.)
    #[serde(rename = "standard_rna")]
    #[default]
    StandardRna,
    /// 10x Flex gene expression (probe-based, multi-barcode)
    #[serde(rename = "flex_gex")]
    FlexGex,
    /// scATAC-seq
    #[serde(rename = "atac")]
    Atac,
}

/// Info for fetching the probe/sample barcode list (for Flex protocols).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SampleBcListInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plist_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    /// Orientation of the whitelist entries relative to how the sample BC
    /// appears in the read. `"forward"` (default) means no transformation;
    /// `"reverse"` means the observed BC on the read is the reverse
    /// complement of the whitelist entry (e.g., 10x Flex v2).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_bc_ori: Option<String>,
}

/// Info for a specific probe set (organism-specific, for Flex protocols).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ProbeSetInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plist_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
}

/// A named resource file (`--seqproc-bind NAME=PATH`) required by a seqproc `.geom` script.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SeqprocResource {
    /// Content-addressed filename under `$ALEVIN_FRY_HOME/plist/`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plist_name: Option<String>,
    /// Remote URL to download the upstream file when absent locally.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    /// Optional extraction recipe turning an upstream vendor file into a
    /// one-barcode-per-line list (`"lines"`, `"csv-column-2"`, `"tsv-column-2"`,
    /// `"quoted"`, `"quoted:<block>"`, `"slice:<start>:<len>"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe: Option<String>,
    /// Optional expected SHA-256 digest (hex) of the extracted barcode list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Optional matching filename under `$ALEVIN_FRY_HOME/tchem_whitelists/`
    /// to reuse locally without re-downloading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tchem_file: Option<String>,
    /// When `true`, format the extracted barcode list as a two-column identity
    /// map (`<bc>\t<bc>`) for `seqproc`'s `map_with_mismatch`.
    #[serde(default)]
    pub identity_map: bool,
}

/// Configuration for chemistries preprocessed in memory by `piscem map-sc --seqproc-geom`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SeqprocConfig {
    /// Geometry string emitted by the `.geom` script and passed to `piscem map-sc -g`.
    pub output_geometry: String,
    /// Relative filename of the `.geom` script under `$ALEVIN_FRY_HOME/seqproc/`
    /// (also resolved from `simpleaf`'s bundled `resources/seqproc/` scripts).
    pub geom_file: String,
    /// Optional remote URL to download updated `.geom` files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geom_url: Option<String>,
    /// Optional expected BLAKE3 digest (hex) of the `.geom` file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geom_blake3: Option<String>,
    /// Named resource bindings (`NAME -> SeqprocResource`) forwarded via `--seqproc-bind`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resources: BTreeMap<String, SeqprocResource>,
    /// Whether `seqproc` already corrects cell barcodes per-segment against whitelists.
    #[serde(default)]
    pub barcodes_corrected_in_seqproc: bool,
}

/// A CustomChemistry is a description of a chemistry that is not
/// covered under the different built-in chemistries.  It defines the
/// relevant information about how a chemistry should be defined including
/// the name, geometry string, potential permit list etc.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CustomChemistry {
    #[serde(default, skip_serializing)]
    pub name: String,
    pub geometry: String,
    #[serde(default = "ExpectedOri::default")]
    pub expected_ori: ExpectedOri,
    #[serde(default = "CustomChemistry::default_version")]
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plist_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "remote_url")]
    pub remote_pl_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
    /// Probe/sample barcode list info (for Flex protocols)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_bc_list: Option<SampleBcListInfo>,
    /// Probe sets keyed by organism (for Flex protocols)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_sets: Option<HashMap<String, ProbeSetInfo>>,
    /// Optional in-memory `seqproc` preprocessing specification for complex chemistries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seqproc: Option<SeqprocConfig>,
}

/// The key to use to query a custom chemistry
/// in the registry.
impl QueryInRegistry for CustomChemistry {
    fn registry_key(&self) -> &str {
        self.name()
    }
}

impl CustomChemistry {
    pub fn simple_custom(geometry: &str) -> Result<CustomChemistry> {
        extract_geometry(geometry)?;
        Ok(CustomChemistry {
            name: geometry.to_string(),
            geometry: geometry.to_string(),
            expected_ori: ExpectedOri::default(),
            version: CustomChemistry::default_version(),
            plist_name: None,
            remote_pl_url: None,
            meta: None,
            sample_bc_list: None,
            probe_sets: None,
            seqproc: None,
        })
    }
    pub fn geometry(&self) -> &str {
        self.geometry.as_str()
    }

    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    pub fn expected_ori(&self) -> &ExpectedOri {
        &self.expected_ori
    }

    pub fn version(&self) -> &String {
        &self.version
    }

    pub fn default_version() -> String {
        String::from("0.0.0")
    }

    pub fn plist_name(&self) -> &Option<String> {
        &self.plist_name
    }

    pub fn remote_pl_url(&self) -> &Option<String> {
        &self.remote_pl_url
    }

    pub fn meta(&self) -> &Option<Value> {
        &self.meta
    }

    /// Get the protocol type from meta.protocol_type, defaulting to StandardRna.
    pub fn protocol_type(&self) -> ProtocolType {
        self.meta
            .as_ref()
            .and_then(|m| m.get("protocol_type"))
            .and_then(|v| serde_json::from_value::<ProtocolType>(v.clone()).ok())
            .unwrap_or_default()
    }

    /// Whether this chemistry is a Flex GEX protocol.
    pub fn is_flex_gex(&self) -> bool {
        self.protocol_type() == ProtocolType::FlexGex
    }

    /// Optional in-memory `seqproc` preprocessing configuration.
    pub fn seqproc(&self) -> Option<&SeqprocConfig> {
        self.seqproc.as_ref()
    }

    /// Whether this chemistry routes through `piscem map-sc --seqproc-geom`.
    pub fn is_seqproc(&self) -> bool {
        self.seqproc.is_some()
    }
}

impl fmt::Display for CustomChemistry {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        writeln!(f, "chemistry name\t: {}", self.name())?;
        writeln!(f, "{}\t: {}", GEOMETRY_KEY, self.geometry())?;
        writeln!(f, "{}\t: {}", EXPECTED_ORI_KEY, self.expected_ori())?;
        if let Some(plist_name) = self.plist_name() {
            writeln!(f, "{}\t: {}", LOCAL_PL_PATH_KEY, plist_name)?;
        }
        if let Some(remote_pl_url) = self.remote_pl_url() {
            writeln!(f, "{}\t: {}", REMOTE_PL_URL_KEY, remote_pl_url)?;
        }
        if let Some(sp) = self.seqproc() {
            writeln!(f, "seqproc geom\t: {}", sp.geom_file)?;
            writeln!(f, "output geometry\t: {}", sp.output_geometry)?;
            if !sp.resources.is_empty() {
                let keys: Vec<&str> = sp.resources.keys().map(String::as_str).collect();
                writeln!(f, "seqproc binds\t: {}", keys.join(", "))?;
            }
        }

        if let Some(serde_json::Value::Object(meta)) = self.meta()
            && !meta.is_empty()
        {
            writeln!(f, "meta\t: {{")?;
            for (k, v) in meta.iter() {
                writeln!(f, "  {}\t: {:#}", k, v)?;
            }
            writeln!(f, "}}")?;
        }
        Ok(())
    }
}

/// Allow obtaining a `serde_json::Value` from a `CustomChemistry`
/// and allow converting a `CustomChemistry` into a `serde_json::Value`.
impl From<CustomChemistry> for Value {
    fn from(cc: CustomChemistry) -> Value {
        serde_json::to_value(cc)
            .expect("Valid chemistry should always be convertible to JSON value")
    }
}

/// This function gets the custom chemistry from the `af_home_path` directory.
/// If the file doesn't exist, it downloads the file from the `url` and saves it
pub fn get_custom_chem_hm(custom_chem_p: &Path) -> Result<HashMap<String, CustomChemistry>> {
    let mut chem_hm: HashMap<String, CustomChemistry> = serde_json::from_value(
        parse_resource_json_file(custom_chem_p, Some(CHEMISTRIES_URL))?,
    )?;
    for (k, v) in chem_hm.iter_mut() {
        validate_geometry(&v.geometry)?;
        if let Some(sp) = &v.seqproc {
            validate_geometry(&sp.output_geometry)?;
        }
        v.name = k.clone();
    }
    Ok(chem_hm)
}

/// convert the custom chemistry hashmap into a `serde_json::Value`
pub fn custom_chem_hm_into_json(custom_chem_hm: HashMap<String, CustomChemistry>) -> Result<Value> {
    let v = serde_json::to_value(custom_chem_hm)?;
    Ok(v)
}

/// This function tries to extract the custom chemistry with the specified name from the provided
/// reader
#[allow(dead_code)]
pub fn get_single_custom_chem_from_reader(
    reader: impl Read,
    key: &str,
) -> Result<Option<CustomChemistry>> {
    let chem_hm: HashMap<String, CustomChemistry> = serde_json::from_reader(reader)?;
    if let Some(chem_v) = chem_hm.get(key) {
        validate_geometry(&chem_v.geometry)?;
        if let Some(sp) = &chem_v.seqproc {
            validate_geometry(&sp.output_geometry)?;
        }
        let mut custom_chem = chem_v.clone();
        custom_chem.name = key.to_owned();
        Ok(Some(custom_chem))
    } else {
        Ok(None)
    }
}

/// This function tries to extract the custom chemistry with the specified name from the custom_chemistries.json file in the `af_home_path` directory.
pub fn get_single_custom_chem_from_file(
    custom_chem_p: &Path,
    key: &str,
) -> Result<Option<CustomChemistry>> {
    let chem_hm: HashMap<String, CustomChemistry> = serde_json::from_value(
        parse_resource_json_file(custom_chem_p, Some(CHEMISTRIES_URL))?,
    )?;
    if let Some(chem_v) = chem_hm.get(key) {
        validate_geometry(&chem_v.geometry)?;
        if let Some(sp) = &chem_v.seqproc {
            validate_geometry(&sp.output_geometry)?;
        }
        let mut custom_chem = chem_v.clone();
        custom_chem.name = key.to_owned();
        Ok(Some(custom_chem))
    } else {
        Ok(None)
    }
}
