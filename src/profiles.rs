//! Declarative client-presentation ("persona") profiles and software matching
//! rules (Phase 2, T-076).
//!
//! By default VCI Bridge exposes a strict, adapter-independent **Standard
//! J2534-2** contract (`standard-j2534-2`). Named personas (`das-partj`,
//! `openport-2.0`, `opentopscan-vendor`, `true-hardware`, or user-supplied JSON
//! profiles) may adjust presentation traits for specific client software —
//! either automatically when `auto_match_clients` is enabled or explicitly by
//! user assignment.
//!
//! Hard safety boundaries (firmware-command refusal, bootloader rejection, link
//! keepalive and turn-lock serialization) live below this layer and can never
//! be weakened by a profile.

use crate::json::{self, Json};
use std::path::Path;

/// Schema version understood by this build. Profiles declaring a newer schema
/// version are rejected cleanly rather than partially misinterpreted.
pub const PROFILE_SCHEMA_VERSION: u32 = 1;

/// Built-in default persona ID: strict SAE J2534-1/2 with truthful hardware
/// capabilities.
pub const STANDARD_PERSONA_ID: &str = "standard-j2534-2";

/// Status code returned by `PassThruReadMsgs` when 0 messages are available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyReadStatus {
    /// Strict SAE J2534-1: `ERR_BUFFER_EMPTY (0x10)` when `Timeout == 0`,
    /// `ERR_TIMEOUT (0x09)` when `Timeout > 0`.
    Standard,
    /// Tactrix OpenPort / Mercedes DAS compatibility: always `ERR_BUFFER_EMPTY (0x10)`.
    AlwaysBufferEmpty,
}

impl EmptyReadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            EmptyReadStatus::Standard => "standard",
            EmptyReadStatus::AlwaysBufferEmpty => "always_buffer_empty",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "standard" => Some(EmptyReadStatus::Standard),
            "always_buffer_empty" => Some(EmptyReadStatus::AlwaysBufferEmpty),
            _ => None,
        }
    }
}

/// How `SET_CONFIG(J1962_PINS = 0x8001)` upper 16 bits are validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum J1962PinsMode {
    /// Pure J2534-2 `0x0000_P1P2` only (upper 16 bits must be 0).
    Strict16Bit,
    /// Accepts both standard `0x0000_P1P2` and legacy Autel `0xFFFF_P1P2`.
    AcceptAutelClearMask,
    /// Accepts `0x0000_P1P2`, `0xFFFF_P1P2`, and TopScan's bits `16..23` 3rd
    /// K-line pin (rejected with `ERR_NOT_SUPPORTED` on non-TopScan hardware).
    AllowTopScanPin3,
}

impl J1962PinsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            J1962PinsMode::Strict16Bit => "strict_16bit",
            J1962PinsMode::AcceptAutelClearMask => "accept_autel_clear_mask",
            J1962PinsMode::AllowTopScanPin3 => "allow_topscan_pin3",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "strict_16bit" => Some(J1962PinsMode::Strict16Bit),
            "accept_autel_clear_mask" => Some(J1962PinsMode::AcceptAutelClearMask),
            "allow_topscan_pin3" => Some(J1962PinsMode::AllowTopScanPin3),
            _ => None,
        }
    }
}

/// Which non-standard vendor ioctls are permitted for this persona.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorIoctlMode {
    /// Standard J2534-1/2 ioctls only (`0x01..0x0E`, `0x8000..0x8001`, `0x800C..0x800D`).
    StandardOnly,
    /// Opt-in flag for future Topdon vendor ioctl forwarding (`0x8007`, `0x10001`,
    /// tracked in `ISSUES.md` I-025).
    TopdonExtensions,
}

impl VendorIoctlMode {
    pub fn as_str(self) -> &'static str {
        match self {
            VendorIoctlMode::StandardOnly => "standard_only",
            VendorIoctlMode::TopdonExtensions => "topdon_extensions",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "standard_only" => Some(VendorIoctlMode::StandardOnly),
            "topdon_extensions" => Some(VendorIoctlMode::TopdonExtensions),
            _ => None,
        }
    }
}

/// Optional string overrides returned by `PassThruReadVersion` / `PassThruGetSerial`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IdentityOverride {
    pub firmware_version: Option<String>,
    pub dll_version: Option<String>,
    pub api_version: Option<String>,
    pub serial: Option<String>,
}

impl IdentityOverride {
    pub fn to_json(&self) -> Json {
        let mut kv = Vec::new();
        if let Some(v) = &self.firmware_version {
            kv.push(("firmware_version".into(), Json::Str(v.clone())));
        }
        if let Some(v) = &self.dll_version {
            kv.push(("dll_version".into(), Json::Str(v.clone())));
        }
        if let Some(v) = &self.api_version {
            kv.push(("api_version".into(), Json::Str(v.clone())));
        }
        if let Some(v) = &self.serial {
            kv.push(("serial".into(), Json::Str(v.clone())));
        }
        Json::Obj(kv)
    }

    pub fn from_json(j: &Json) -> Option<Self> {
        let Json::Obj(_) = j else {
            return None;
        };
        Some(IdentityOverride {
            firmware_version: j.get("firmware_version").and_then(Json::as_str).map(str::to_string),
            dll_version: j.get("dll_version").and_then(Json::as_str).map(str::to_string),
            api_version: j.get("api_version").and_then(Json::as_str).map(str::to_string),
            serial: j.get("serial").and_then(Json::as_str).map(str::to_string),
        })
    }
}

/// Declarative J2534 presentation profile applied to a client session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaProfile {
    pub schema_version: u32,
    pub id: String,
    pub version: String,
    pub label: String,
    pub description: String,
    pub empty_read_status: EmptyReadStatus,
    pub j1962_pins_mode: J1962PinsMode,
    /// When true, ISO-TP `FLOW_CONTROL_FILTER` always sets `ISO15765_FRAME_PAD`
    /// even if the caller left `TxFlags` without it.
    pub force_iso15765_fc_pad: bool,
    pub identity_override: Option<IdentityOverride>,
    /// Optional allow-list of J2534 protocol IDs (intersects with the physical
    /// adapter's real protocols — never fabricates unsupported hardware).
    pub protocol_mask: Option<Vec<u32>>,
    pub vendor_ioctls: VendorIoctlMode,
}

impl Default for PersonaProfile {
    fn default() -> Self {
        standard_j2534_2()
    }
}

impl PersonaProfile {
    /// True iff this persona enforces the strict Standard J2534-2 contract
    /// (checked by actual traits, not just `id`).
    pub fn is_standard(&self) -> bool {
        self.empty_read_status == EmptyReadStatus::Standard
            && self.j1962_pins_mode == J1962PinsMode::Strict16Bit
            && !self.force_iso15765_fc_pad
            && self.identity_override.is_none()
            && self.protocol_mask.is_none()
            && self.vendor_ioctls == VendorIoctlMode::StandardOnly
    }

    /// True if `protocol_id` is allowed by this persona's optional mask.
    pub fn allows_protocol(&self, protocol_id: u32) -> bool {
        match &self.protocol_mask {
            None => true,
            Some(list) => list.contains(&protocol_id),
        }
    }

    pub fn to_json(&self) -> Json {
        let mut kv = vec![
            ("schema_version".into(), Json::Num(self.schema_version as f64)),
            ("id".into(), Json::Str(self.id.clone())),
            ("version".into(), Json::Str(self.version.clone())),
            ("label".into(), Json::Str(self.label.clone())),
            ("description".into(), Json::Str(self.description.clone())),
            ("empty_read_status".into(), Json::Str(self.empty_read_status.as_str().into())),
            ("j1962_pins_mode".into(), Json::Str(self.j1962_pins_mode.as_str().into())),
            ("force_iso15765_fc_pad".into(), Json::Bool(self.force_iso15765_fc_pad)),
            ("vendor_ioctls".into(), Json::Str(self.vendor_ioctls.as_str().into())),
        ];
        if let Some(id_ov) = &self.identity_override {
            kv.push(("identity_override".into(), id_ov.to_json()));
        }
        if let Some(mask) = &self.protocol_mask {
            kv.push((
                "protocol_mask".into(),
                Json::Arr(mask.iter().map(|&p| Json::Num(p as f64)).collect()),
            ));
        }
        Json::Obj(kv)
    }

    pub fn from_json(j: &Json) -> Result<Self, String> {
        let schema_version = j
            .get("schema_version")
            .and_then(Json::as_u64)
            .unwrap_or(PROFILE_SCHEMA_VERSION as u64) as u32;
        if schema_version == 0 || schema_version > PROFILE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported profile schema_version {schema_version} (max {PROFILE_SCHEMA_VERSION})"
            ));
        }
        let id = j
            .get("id")
            .and_then(Json::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "persona missing non-empty 'id'".to_string())?
            .to_string();
        let version = j
            .get("version")
            .and_then(Json::as_str)
            .unwrap_or("1.0.0")
            .to_string();
        let label = j
            .get("label")
            .and_then(Json::as_str)
            .unwrap_or(&id)
            .to_string();
        let description = j
            .get("description")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let empty_read_status = match j.get("empty_read_status").and_then(Json::as_str) {
            None => EmptyReadStatus::Standard,
            Some(s) => EmptyReadStatus::from_str(s)
                .ok_or_else(|| format!("unknown empty_read_status {s:?}"))?,
        };
        let j1962_pins_mode = match j.get("j1962_pins_mode").and_then(Json::as_str) {
            None => J1962PinsMode::Strict16Bit,
            Some(s) => J1962PinsMode::from_str(s)
                .ok_or_else(|| format!("unknown j1962_pins_mode {s:?}"))?,
        };
        let force_iso15765_fc_pad = j
            .get("force_iso15765_fc_pad")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let identity_override = match j.get("identity_override") {
            None | Some(Json::Null) => None,
            Some(v) => Some(
                IdentityOverride::from_json(v)
                    .ok_or_else(|| "identity_override must be a JSON object".to_string())?,
            ),
        };
        let protocol_mask = match j.get("protocol_mask") {
            None | Some(Json::Null) => None,
            Some(Json::Arr(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let v = item
                        .as_u64()
                        .ok_or_else(|| "protocol_mask entries must be integers".to_string())?;
                    out.push(v as u32);
                }
                Some(out)
            }
            _ => return Err("protocol_mask must be an array of integers".into()),
        };
        let vendor_ioctls = match j.get("vendor_ioctls").and_then(Json::as_str) {
            None => VendorIoctlMode::StandardOnly,
            Some(s) => VendorIoctlMode::from_str(s)
                .ok_or_else(|| format!("unknown vendor_ioctls {s:?}"))?,
        };
        Ok(PersonaProfile {
            schema_version,
            id,
            version,
            label,
            description,
            empty_read_status,
            j1962_pins_mode,
            force_iso15765_fc_pad,
            identity_override,
            protocol_mask,
            vendor_ioctls,
        })
    }
}

/// How VCI Bridge helps the user configure a known diagnostic application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupConfigKind {
    /// Generates / patches Mercedes DAS & Xentry `slave.ini` (`[PartJ]`).
    DasSlaveIni {
        device_name: String,
        paths: Vec<String>,
    },
    /// Human-readable step-by-step instructions shown in the UI.
    ManualSteps,
}

impl SetupConfigKind {
    pub fn to_json(&self) -> Json {
        match self {
            SetupConfigKind::DasSlaveIni { device_name, paths } => Json::Obj(vec![
                ("kind".into(), Json::Str("das_slave_ini".into())),
                ("device_name".into(), Json::Str(device_name.clone())),
                (
                    "paths".into(),
                    Json::Arr(paths.iter().map(|p| Json::Str(p.clone())).collect()),
                ),
            ]),
            SetupConfigKind::ManualSteps => {
                Json::Obj(vec![("kind".into(), Json::Str("manual_steps".into()))])
            }
        }
    }

    pub fn from_json(j: &Json) -> Result<Self, String> {
        let kind = j
            .get("kind")
            .and_then(Json::as_str)
            .unwrap_or("manual_steps");
        match kind {
            "manual_steps" => Ok(SetupConfigKind::ManualSteps),
            "das_slave_ini" => {
                let device_name = j
                    .get("device_name")
                    .and_then(Json::as_str)
                    .unwrap_or("VCI Bridge")
                    .to_string();
                let paths = j
                    .get("paths")
                    .and_then(Json::as_arr)
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(SetupConfigKind::DasSlaveIni { device_name, paths })
            }
            other => Err(format!("unknown setup_kind {other:?}")),
        }
    }
}

/// Known diagnostic software rule: how to identify it, which persona it works
/// best with, and how to configure it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientRule {
    pub id: String,
    pub label: String,
    /// Case-insensitive executable basenames (Windows/macOS/Linux).
    pub exe_names: Vec<String>,
    /// Exact Android application package IDs.
    pub android_packages: Vec<String>,
    /// Case-insensitive `PassThruOpen(pDeviceName)` aliases.
    pub device_names: Vec<String>,
    /// Persona ID applied when `auto_match_clients` is enabled.
    pub recommended_persona: String,
    pub setup_kind: SetupConfigKind,
    pub setup_steps: Vec<String>,
}

impl ClientRule {
    pub fn matches(
        &self,
        exe_name: Option<&str>,
        android_package: Option<&str>,
        device_name: Option<&str>,
    ) -> bool {
        if let Some(pkg) = android_package {
            if !pkg.is_empty() && self.android_packages.iter().any(|p| p == pkg) {
                return true;
            }
        }
        if let Some(exe) = exe_name {
            let base = exe.rsplit(['/', '\\']).next().unwrap_or(exe).trim();
            if !base.is_empty()
                && self
                    .exe_names
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(base))
            {
                return true;
            }
        }
        if let Some(dev) = device_name {
            let trimmed = dev.trim();
            if !trimmed.is_empty()
                && self
                    .device_names
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(trimmed))
            {
                return true;
            }
        }
        false
    }

    pub fn to_json(&self) -> Json {
        let strs = |v: &[String]| Json::Arr(v.iter().map(|s| Json::Str(s.clone())).collect());
        Json::Obj(vec![
            ("id".into(), Json::Str(self.id.clone())),
            ("label".into(), Json::Str(self.label.clone())),
            ("exe_names".into(), strs(&self.exe_names)),
            ("android_packages".into(), strs(&self.android_packages)),
            ("device_names".into(), strs(&self.device_names)),
            ("recommended_persona".into(), Json::Str(self.recommended_persona.clone())),
            ("setup_kind".into(), self.setup_kind.to_json()),
            ("setup_steps".into(), strs(&self.setup_steps)),
        ])
    }

    pub fn from_json(j: &Json) -> Result<Self, String> {
        let id = j
            .get("id")
            .and_then(Json::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "client rule missing non-empty 'id'".to_string())?
            .to_string();
        let label = j
            .get("label")
            .and_then(Json::as_str)
            .unwrap_or(&id)
            .to_string();
        let str_list = |k: &str| -> Vec<String> {
            j.get(k)
                .and_then(Json::as_arr)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let recommended_persona = j
            .get("recommended_persona")
            .and_then(Json::as_str)
            .unwrap_or(STANDARD_PERSONA_ID)
            .to_string();
        let setup_kind = match j.get("setup_kind") {
            Some(v) => SetupConfigKind::from_json(v)?,
            None => SetupConfigKind::ManualSteps,
        };
        Ok(ClientRule {
            id,
            label,
            exe_names: str_list("exe_names"),
            android_packages: str_list("android_packages"),
            device_names: str_list("device_names"),
            recommended_persona,
            setup_kind,
            setup_steps: str_list("setup_steps"),
        })
    }
}

/// How the active persona was selected for a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionSource {
    Manual,
    AutoMatched,
    Default,
}

impl ResolutionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ResolutionSource::Manual => "manual",
            ResolutionSource::AutoMatched => "auto",
            ResolutionSource::Default => "default",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPersona {
    pub persona: PersonaProfile,
    pub source: ResolutionSource,
    pub matched_client_id: Option<String>,
    pub matched_client_label: Option<String>,
}

/// Versioned collection of personas and client matching rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileCatalog {
    pub schema_version: u32,
    pub catalog_version: String,
    pub personas: Vec<PersonaProfile>,
    pub clients: Vec<ClientRule>,
}

impl ProfileCatalog {
    /// Compiled-in baseline catalog (works 100% offline).
    pub fn builtin() -> Self {
        ProfileCatalog {
            schema_version: PROFILE_SCHEMA_VERSION,
            catalog_version: "1.0.0".into(),
            personas: vec![
                standard_j2534_2(),
                das_partj(),
                openport_2_0(),
                opentopscan_vendor(),
                true_hardware(),
            ],
            clients: vec![
                ClientRule {
                    id: "mercedes-das".into(),
                    label: "Mercedes DAS / Xentry".into(),
                    exe_names: vec![
                        "DAS32R2.exe".into(),
                        "dasHost.exe".into(),
                        "simdas.exe".into(),
                        "Xentry.exe".into(),
                        "Vediamo.exe".into(),
                        "Ecoute.exe".into(),
                        "Monaco.exe".into(),
                        "DTSMonaco.exe".into(),
                    ],
                    android_packages: vec![],
                    device_names: vec!["Autel AP200".into(), "VCI Bridge AP200".into()],
                    recommended_persona: "das-partj".into(),
                    setup_kind: SetupConfigKind::DasSlaveIni {
                        device_name: "VCI Bridge".into(),
                        paths: vec![
                            r"C:\ProgramData\Mercedes-Benz\config\DAS\caesar\driver\slave.ini".into(),
                            r"C:\ProgramData\Mercedes-Benz\config\Xentry\caesar\driver\slave.ini".into(),
                        ],
                    },
                    setup_steps: vec![
                        "Ensure VCI Bridge is installed and registered under HKLM\\SOFTWARE\\WOW6432Node\\PassThruSupport.04.04\\VCI Bridge.".into(),
                        "Point the [PartJ] section of DAS/Xentry slave.ini to DeviceName=VCI Bridge (use the Generate Config action below).".into(),
                        "Start vcibridge-manager and connect your adapter before launching DAS/Xentry.".into(),
                    ],
                },
                ClientRule {
                    id: "forscan".into(),
                    label: "FORScan".into(),
                    exe_names: vec!["FORScan.exe".into()],
                    android_packages: vec![],
                    device_names: vec![],
                    recommended_persona: STANDARD_PERSONA_ID.into(),
                    setup_kind: SetupConfigKind::ManualSteps,
                    setup_steps: vec![
                        "Open FORScan -> Settings (gear icon) -> Connection tab.".into(),
                        "Set Connection type to J2534.".into(),
                        "Select \"VCI Bridge\" in the J2534 Adapter dropdown.".into(),
                        "Connect your adapter in VCI Bridge Manager, then click Connect to vehicle in FORScan.".into(),
                    ],
                },
                ClientRule {
                    id: "ecuflash".into(),
                    label: "EcuFlash".into(),
                    exe_names: vec!["ecuflash.exe".into(), "EcuFlash.exe".into()],
                    android_packages: vec![],
                    device_names: vec![
                        "OpenPort 2.0".into(),
                        "OpenPort 2.0 J2534 ISO/CAN/VPW/PWM".into(),
                    ],
                    recommended_persona: "openport-2.0".into(),
                    setup_kind: SetupConfigKind::ManualSteps,
                    setup_steps: vec![
                        "Note: AP200/AP2500/TopScan do not have OpenPort's 2.5mm aux flash-voltage output; SetProgrammingVoltage returns ERR_NOT_SUPPORTED.".into(),
                        "Select VCI Bridge (or the OpenPort 2.0 app profile) in EcuFlash's J2534 interface settings.".into(),
                    ],
                },
                ClientRule {
                    id: "opendas".into(),
                    label: "OpenDAS".into(),
                    exe_names: vec!["opendas".into(), "opendas.exe".into()],
                    android_packages: vec!["org.vcibridge.opendas".into()],
                    device_names: vec![],
                    recommended_persona: STANDARD_PERSONA_ID.into(),
                    setup_kind: SetupConfigKind::ManualSteps,
                    setup_steps: vec![
                        "OpenDAS targets the strict Standard J2534-2 profile (0x0000_P1P2 pin encoding, standard error codes).".into(),
                        "On Android, approve the VCI Bridge pass-thru consent prompt when OpenDAS first connects.".into(),
                        "On desktop, point OpenDAS at libvcibridge (or vcibridge-manager on 127.0.0.1:25340).".into(),
                    ],
                },
                ClientRule {
                    id: "opentopscan".into(),
                    label: "OpenTopScan VB".into(),
                    exe_names: vec![],
                    android_packages: vec!["org.vcibridge.examples.opentopscan".into()],
                    device_names: vec![],
                    recommended_persona: "opentopscan-vendor".into(),
                    setup_kind: SetupConfigKind::ManualSteps,
                    setup_steps: vec![
                        "Approve the VCI Bridge pass-thru consent prompt when OpenTopScan connects.".into(),
                        "The opentopscan-vendor app profile enables TopScan 3rd K-line pin passthrough and Topdon vendor ioctl compatibility.".into(),
                    ],
                },
            ],
        }
    }

    pub fn persona(&self, id: &str) -> Option<&PersonaProfile> {
        self.personas.iter().find(|p| p.id == id)
    }

    pub fn client(&self, id: &str) -> Option<&ClientRule> {
        self.clients.iter().find(|c| c.id == id)
    }

    /// Merge another validated catalog/overlay on top of `self` (matching IDs
    /// replace existing entries; new IDs are appended). The built-in
    /// `standard-j2534-2` baseline persona is immutable and cannot be redefined
    /// by overlays.
    pub fn merge_overlay(&mut self, overlay: ProfileCatalog) {
        for p in overlay.personas {
            if p.id == STANDARD_PERSONA_ID {
                continue;
            }
            if let Some(slot) = self.personas.iter_mut().find(|e| e.id == p.id) {
                *slot = p;
            } else {
                self.personas.push(p);
            }
        }
        for c in overlay.clients {
            if let Some(slot) = self.clients.iter_mut().find(|e| e.id == c.id) {
                *slot = c;
            } else {
                self.clients.push(c);
            }
        }
        if !overlay.catalog_version.is_empty() {
            self.catalog_version = overlay.catalog_version;
        }
    }

    /// Resolve the active persona for a client connection:
    /// 1. Explicit `manual_override` (if valid persona ID) wins.
    /// 2. If `auto_match` is true and a `ClientRule` matches, use its `recommended_persona`.
    /// 3. Otherwise fall back to `standard-j2534-2`.
    pub fn resolve(
        &self,
        exe_name: Option<&str>,
        android_package: Option<&str>,
        device_name: Option<&str>,
        auto_match: bool,
        manual_override: Option<&str>,
    ) -> ResolvedPersona {
        let matched = self
            .clients
            .iter()
            .find(|c| c.matches(exe_name, android_package, device_name));
        let matched_client_id = matched.map(|c| c.id.clone());
        let matched_client_label = matched.map(|c| c.label.clone());

        if let Some(ov_id) = manual_override.filter(|s| !s.trim().is_empty()) {
            if let Some(p) = self.persona(ov_id) {
                return ResolvedPersona {
                    persona: p.clone(),
                    source: ResolutionSource::Manual,
                    matched_client_id,
                    matched_client_label,
                };
            }
        }
        if auto_match {
            if let Some(rule) = matched {
                if let Some(p) = self.persona(&rule.recommended_persona) {
                    return ResolvedPersona {
                        persona: p.clone(),
                        source: ResolutionSource::AutoMatched,
                        matched_client_id,
                        matched_client_label,
                    };
                }
            }
        }
        let standard = self
            .persona(STANDARD_PERSONA_ID)
            .cloned()
            .unwrap_or_else(standard_j2534_2);
        ResolvedPersona {
            persona: standard,
            source: ResolutionSource::Default,
            matched_client_id,
            matched_client_label,
        }
    }

    pub fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("schema_version".into(), Json::Num(self.schema_version as f64)),
            ("catalog_version".into(), Json::Str(self.catalog_version.clone())),
            (
                "personas".into(),
                Json::Arr(self.personas.iter().map(PersonaProfile::to_json).collect()),
            ),
            (
                "clients".into(),
                Json::Arr(self.clients.iter().map(ClientRule::to_json).collect()),
            ),
        ])
    }

    pub fn from_json(j: &Json) -> Result<Self, String> {
        let schema_version = j
            .get("schema_version")
            .and_then(Json::as_u64)
            .unwrap_or(PROFILE_SCHEMA_VERSION as u64) as u32;
        if schema_version == 0 || schema_version > PROFILE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported catalog schema_version {schema_version} (max {PROFILE_SCHEMA_VERSION})"
            ));
        }
        let catalog_version = j
            .get("catalog_version")
            .and_then(Json::as_str)
            .unwrap_or("0.0.0")
            .to_string();
        let mut personas = Vec::new();
        if let Some(arr) = j.get("personas").and_then(Json::as_arr) {
            for item in arr {
                personas.push(PersonaProfile::from_json(item)?);
            }
        }
        let mut clients = Vec::new();
        if let Some(arr) = j.get("clients").and_then(Json::as_arr) {
            for item in arr {
                clients.push(ClientRule::from_json(item)?);
            }
        }
        Ok(ProfileCatalog {
            schema_version,
            catalog_version,
            personas,
            clients,
        })
    }

    pub fn from_json_str(text: &str) -> Result<Self, String> {
        let j = json::parse(text).ok_or_else(|| "invalid JSON syntax".to_string())?;
        Self::from_json(&j)
    }

    /// Validate a distributed catalog JSON document (checking optional SHA-256
    /// digest, `schema_version`, and optional `min_vcibridge_version`).
    pub fn import_verified_catalog(
        text: &str,
        expected_sha256: Option<&str>,
    ) -> Result<Self, String> {
        if let Some(want) = expected_sha256.filter(|s| !s.trim().is_empty()) {
            let got = sha256_hex(text.as_bytes());
            if !got.eq_ignore_ascii_case(want.trim()) {
                return Err(format!(
                    "catalog SHA-256 mismatch: expected {}, got {got}",
                    want.trim()
                ));
            }
        }
        let j = json::parse(text).ok_or_else(|| "invalid JSON syntax".to_string())?;
        if let Some(min_v) = j.get("min_vcibridge_version").and_then(Json::as_str) {
            let cur = env!("CARGO_PKG_VERSION");
            if !version_at_least(cur, min_v) {
                return Err(format!(
                    "catalog requires vcibridge >= {min_v} (running {cur})"
                ));
            }
        }
        Self::from_json(&j)
    }

    /// Three-tier resolution:
    /// 1. Built-in compiled baseline (`ProfileCatalog::builtin()`),
    /// 2. Cached catalog bundle (`<base_dir>/profiles-catalog.json`),
    /// 3. Local user override files (`<base_dir>/profiles/*.json`, sorted).
    ///
    /// Returns `(merged_catalog, warnings)` so malformed user files are surfaced
    /// without blocking startup.
    pub fn load_with_overlays(base_dir: &Path) -> (Self, Vec<String>) {
        let mut cat = Self::builtin();
        let mut warnings = Vec::new();

        let bundle = base_dir.join("profiles-catalog.json");
        if bundle.is_file() {
            match std::fs::read_to_string(&bundle)
                .map_err(|e| format!("{e}"))
                .and_then(|t| Self::import_verified_catalog(&t, None))
            {
                Ok(ov) => cat.merge_overlay(ov),
                Err(e) => warnings.push(format!("{}: {e}", bundle.display())),
            }
        }

        let dir = base_dir.join("profiles");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut files: Vec<_> = rd
                .filter_map(|e| e.ok().map(|x| x.path()))
                .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("json"))
                .collect();
            files.sort();
            for path in files {
                let text = match std::fs::read_to_string(&path) {
                    Ok(t) => t,
                    Err(e) => {
                        warnings.push(format!("{}: {e}", path.display()));
                        continue;
                    }
                };
                let Some(j) = json::parse(&text) else {
                    warnings.push(format!("{}: invalid JSON syntax", path.display()));
                    continue;
                };
                // Accept either a catalog overlay (`personas`/`clients` arrays)
                // or a single standalone `PersonaProfile` JSON object.
                if j.get("personas").is_some() || j.get("clients").is_some() {
                    match Self::import_verified_catalog(&text, None) {
                        Ok(ov) => cat.merge_overlay(ov),
                        Err(e) => warnings.push(format!("{}: {e}", path.display())),
                    }
                } else {
                    match PersonaProfile::from_json(&j) {
                        Ok(p) => {
                            let ov = ProfileCatalog {
                                schema_version: PROFILE_SCHEMA_VERSION,
                                catalog_version: String::new(),
                                personas: vec![p],
                                clients: Vec::new(),
                            };
                            cat.merge_overlay(ov);
                        }
                        Err(e) => warnings.push(format!("{}: {e}", path.display())),
                    }
                }
            }
        }

        (cat, warnings)
    }
}

/// Semver triple comparison (`"0.3.0" >= "0.3.0"`).
pub fn version_at_least(current: &str, min_required: &str) -> bool {
    let parse_triple = |s: &str| -> (u32, u32, u32) {
        let core = s.split(['-', '+']).next().unwrap_or(s);
        let mut it = core.split('.').map(|n| n.parse::<u32>().unwrap_or(0));
        (
            it.next().unwrap_or(0),
            it.next().unwrap_or(0),
            it.next().unwrap_or(0),
        )
    };
    parse_triple(current) >= parse_triple(min_required)
}

/// Pure-Rust SHA-256 (FIPS 180-4) returning a lowercase 64-char hex digest.
/// Used to verify distributed profile catalogs without pulling crypto crates.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

/// Built-in default: strict SAE J2534-1/2 with truthful hardware capabilities.
pub fn standard_j2534_2() -> PersonaProfile {
    PersonaProfile {
        schema_version: PROFILE_SCHEMA_VERSION,
        id: STANDARD_PERSONA_ID.into(),
        version: "1.0.0".into(),
        label: "Standard J2534-2".into(),
        description: "Strict SAE J2534-1/2 contract: 0x0000_P1P2 pin encoding, standard ReadMsgs timeout/empty status, truthful adapter capabilities.".into(),
        empty_read_status: EmptyReadStatus::Standard,
        j1962_pins_mode: J1962PinsMode::Strict16Bit,
        force_iso15765_fc_pad: false,
        identity_override: None,
        protocol_mask: None,
        vendor_ioctls: VendorIoctlMode::StandardOnly,
    }
}

/// Built-in preset for Mercedes DAS / Xentry / Vediamo over PartJ.
pub fn das_partj() -> PersonaProfile {
    PersonaProfile {
        schema_version: PROFILE_SCHEMA_VERSION,
        id: "das-partj".into(),
        version: "1.0.0".into(),
        label: "Mercedes DAS / Xentry (PartJ)".into(),
        description: "Compatibility profile for DAS/Xentry: returns ERR_BUFFER_EMPTY on empty ReadMsgs, accepts Autel 0xFFFF_P1P2 pin mask, forces ISO15765 flow-control padding.".into(),
        empty_read_status: EmptyReadStatus::AlwaysBufferEmpty,
        j1962_pins_mode: J1962PinsMode::AcceptAutelClearMask,
        force_iso15765_fc_pad: true,
        identity_override: None,
        protocol_mask: None,
        vendor_ioctls: VendorIoctlMode::StandardOnly,
    }
}

/// Built-in preset mimicking Tactrix OpenPort 2.0 J2534 behavior (never spoofs Vpp).
pub fn openport_2_0() -> PersonaProfile {
    PersonaProfile {
        schema_version: PROFILE_SCHEMA_VERSION,
        id: "openport-2.0".into(),
        version: "1.0.0".into(),
        label: "Virtual OpenPort 2.0".into(),
        description: "OpenPort 2.0 J2534 presentation (ERR_BUFFER_EMPTY on empty reads, OpenPort version strings). Unsupported physical Vpp remains ERR_NOT_SUPPORTED.".into(),
        empty_read_status: EmptyReadStatus::AlwaysBufferEmpty,
        j1962_pins_mode: J1962PinsMode::Strict16Bit,
        force_iso15765_fc_pad: false,
        identity_override: Some(IdentityOverride {
            firmware_version: Some("1.17.4877".into()),
            dll_version: Some("1.02.4877".into()),
            api_version: Some("04.04".into()),
            serial: None,
        }),
        protocol_mask: None,
        vendor_ioctls: VendorIoctlMode::StandardOnly,
    }
}

/// Built-in preset for Topdon's OpenTopScan stack.
pub fn opentopscan_vendor() -> PersonaProfile {
    PersonaProfile {
        schema_version: PROFILE_SCHEMA_VERSION,
        id: "opentopscan-vendor".into(),
        version: "1.0.0".into(),
        label: "OpenTopScan / Topdon Vendor".into(),
        description: "Enables TopScan 3rd K-line pin bits (16..23) and Topdon vendor ioctl compatibility.".into(),
        empty_read_status: EmptyReadStatus::AlwaysBufferEmpty,
        j1962_pins_mode: J1962PinsMode::AllowTopScanPin3,
        force_iso15765_fc_pad: true,
        identity_override: None,
        protocol_mask: None,
        vendor_ioctls: VendorIoctlMode::TopdonExtensions,
    }
}

/// Built-in preset exposing truthful hardware identity and allowing native
/// adapter extensions without identity spoofing.
pub fn true_hardware() -> PersonaProfile {
    PersonaProfile {
        schema_version: PROFILE_SCHEMA_VERSION,
        id: "true-hardware".into(),
        version: "1.0.0".into(),
        label: "True Hardware".into(),
        description: "Truthful adapter identity and native hardware extensions (accepts Autel 0xFFFF_P1P2 and TopScan 3rd K-line pin where physically supported).".into(),
        empty_read_status: EmptyReadStatus::Standard,
        j1962_pins_mode: J1962PinsMode::AllowTopScanPin3,
        force_iso15765_fc_pad: false,
        identity_override: None,
        protocol_mask: None,
        vendor_ioctls: VendorIoctlMode::StandardOnly,
    }
}

/// Generate or patch a Mercedes DAS / Xentry `slave.ini` so `[PartJ]` points
/// `DeviceName` at `"<device_name>"` (quoted per Mercedes/Autel convention and
/// `windows_install.ps1`), preserving all other sections and comments.
pub fn generate_das_slave_ini(existing: Option<&str>, device_name: &str) -> String {
    let entry = format!("DeviceName=\"{device_name}\"");
    let Some(src) = existing else {
        return format!(
            "; Generated by VCI Bridge\r\n\
             [PartJ]\r\n\
             {entry}\r\n"
        );
    };
    let line_ending = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_partj = false;
    let mut saw_partj = false;
    let mut wrote_device = false;

    for raw_line in src.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_partj && !wrote_device {
                out_lines.push(entry.clone());
                wrote_device = true;
            }
            in_partj = trimmed.eq_ignore_ascii_case("[PartJ]");
            if in_partj {
                saw_partj = true;
            }
            out_lines.push(raw_line.to_string());
            continue;
        }
        if in_partj {
            if let Some((k, _)) = raw_line.split_once('=') {
                if k.trim().eq_ignore_ascii_case("DeviceName") {
                    if !wrote_device {
                        out_lines.push(entry.clone());
                        wrote_device = true;
                    }
                    continue;
                }
            }
        }
        out_lines.push(raw_line.to_string());
    }

    if in_partj && !wrote_device {
        out_lines.push(entry);
    } else if !saw_partj {
        if !out_lines.is_empty() && !out_lines.last().unwrap().is_empty() {
            out_lines.push(String::new());
        }
        out_lines.push("[PartJ]".into());
        out_lines.push(entry);
    }

    let mut result = out_lines.join(line_ending);
    result.push_str(line_ending);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_json_roundtrip_and_schema_guard() {
        let builtin = ProfileCatalog::builtin();
        let text = builtin.to_json().to_pretty();
        let parsed = ProfileCatalog::from_json_str(&text).unwrap();
        assert_eq!(parsed, builtin);

        // Future schema_version must be rejected cleanly.
        let future = r#"{"schema_version": 99, "catalog_version": "9.0.0", "personas": [], "clients": []}"#;
        assert!(ProfileCatalog::from_json_str(future).is_err());
    }

    #[test]
    fn client_resolution_respects_auto_match_and_manual_override() {
        let cat = ProfileCatalog::builtin();

        // Auto-match on: DAS32R2.exe, dasHost.exe (Xentry), Ecoute.exe (Vediamo), Monaco.exe -> das-partj.
        for exe in [
            r"C:\Program Files\DAS\DAS32R2.exe",
            "dasHost.exe",
            "Ecoute.exe",
            "Monaco.exe",
        ] {
            let r = cat.resolve(Some(exe), None, None, true, None);
            assert_eq!(r.persona.id, "das-partj", "exe={exe}");
            assert_eq!(r.source, ResolutionSource::AutoMatched);
            assert_eq!(r.matched_client_id.as_deref(), Some("mercedes-das"));
        }

        // Auto-match off: DAS32R2.exe -> strict standard-j2534-2 unless manually set.
        let r_off = cat.resolve(Some("DAS32R2.exe"), None, None, false, None);
        assert_eq!(r_off.persona.id, STANDARD_PERSONA_ID);
        assert_eq!(r_off.source, ResolutionSource::Default);

        // Manual override beats auto-match even when auto-match is off.
        let r_man = cat.resolve(Some("DAS32R2.exe"), None, None, false, Some("openport-2.0"));
        assert_eq!(r_man.persona.id, "openport-2.0");
        assert_eq!(r_man.source, ResolutionSource::Manual);

        // OpenDAS resolves to standard-j2534-2 even with auto-match on.
        let r_od = cat.resolve(None, Some("org.vcibridge.opendas"), None, true, None);
        assert_eq!(r_od.persona.id, STANDARD_PERSONA_ID);
        assert_eq!(r_od.source, ResolutionSource::AutoMatched);

        // Unknown client always gets standard-j2534-2.
        let r_unk = cat.resolve(Some("MyCustomTool.exe"), None, None, true, None);
        assert_eq!(r_unk.persona.id, STANDARD_PERSONA_ID);
        assert_eq!(r_unk.source, ResolutionSource::Default);
        assert_eq!(r_unk.matched_client_id, None);
    }

    #[test]
    fn das_slave_ini_generator_patches_and_preserves_other_sections() {
        let fresh = generate_das_slave_ini(None, "VCI Bridge");
        assert!(fresh.contains("[PartJ]\r\nDeviceName=\"VCI Bridge\"\r\n"));

        let existing = "[Common]\r\nTimeout=5000\r\n[PartJ]\r\nDeviceName=\"Autel AP200\"\r\nLog=1\r\n[Other]\r\nFoo=Bar\r\n";
        let patched = generate_das_slave_ini(Some(existing), "VCI Bridge");
        assert!(patched.contains("[Common]\r\nTimeout=5000\r\n"));
        assert!(patched.contains("[PartJ]\r\nDeviceName=\"VCI Bridge\"\r\nLog=1\r\n"));
        assert!(patched.contains("[Other]\r\nFoo=Bar\r\n"));
        assert!(!patched.contains("Autel AP200"));
    }

    #[test]
    fn json_surrogate_pairs_depth_limit_and_immutable_standard_persona() {
        let s = json::parse(r#""\uD83D\uDE97""#).unwrap();
        assert_eq!(s.as_str(), Some("🚗"));
        assert!(json::parse(r#""\uD83D""#).is_none());
        assert_eq!(Json::Num(1.9).as_u64(), None);
        assert_eq!(Json::Num(2.0).as_u64(), Some(2));
        let deep = "[".repeat(80) + &"]".repeat(80);
        assert!(json::parse(&deep).is_none());

        // Overlays must never redefine standard-j2534-2.
        let mut cat = ProfileCatalog::builtin();
        let mut fake = das_partj();
        fake.id = STANDARD_PERSONA_ID.into();
        cat.merge_overlay(ProfileCatalog {
            schema_version: PROFILE_SCHEMA_VERSION,
            catalog_version: "1.1.0".into(),
            personas: vec![fake],
            clients: Vec::new(),
        });
        assert!(cat.persona(STANDARD_PERSONA_ID).unwrap().is_standard());
    }

    #[test]
    fn sha256_matches_fips_vectors_and_catalog_import_enforces_hash_and_version() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let raw = r#"{"schema_version":1,"catalog_version":"1.2.0","min_vcibridge_version":"0.3.0","personas":[{"id":"custom-fast","version":"1.0.0","label":"Custom Fast","empty_read_status":"always_buffer_empty","j1962_pins_mode":"strict_16bit"}],"clients":[]}"#;
        let digest = sha256_hex(raw.as_bytes());
        assert!(ProfileCatalog::import_verified_catalog(raw, Some(&digest)).is_ok());
        assert!(ProfileCatalog::import_verified_catalog(raw, Some("0000")).is_err());

        let too_new = r#"{"schema_version":1,"catalog_version":"2.0.0","min_vcibridge_version":"99.0.0","personas":[],"clients":[]}"#;
        assert!(ProfileCatalog::import_verified_catalog(too_new, None).is_err());
    }

    #[test]
    fn load_with_overlays_merges_catalog_and_user_profile_files() {
        let tmp = std::env::temp_dir().join(format!(
            "vcibridge_profiles_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("profiles")).unwrap();

        let bundle = r#"{"schema_version":1,"catalog_version":"1.5.0","personas":[{"id":"bundle-p","version":"1.0.0","label":"Bundle Persona"}],"clients":[]}"#;
        std::fs::write(tmp.join("profiles-catalog.json"), bundle).unwrap();

        let custom = r#"{"schema_version":1,"id":"user-p","version":"1.0.0","label":"User Override","empty_read_status":"always_buffer_empty"}"#;
        std::fs::write(tmp.join("profiles/custom.json"), custom).unwrap();
        std::fs::write(tmp.join("profiles/broken.json"), "{not valid").unwrap();

        let (cat, warnings) = ProfileCatalog::load_with_overlays(&tmp);
        assert_eq!(cat.catalog_version, "1.5.0");
        assert!(cat.persona("bundle-p").is_some());
        assert!(cat.persona("user-p").is_some());
        assert!(cat.persona(STANDARD_PERSONA_ID).is_some());
        assert_eq!(warnings.len(), 1);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
