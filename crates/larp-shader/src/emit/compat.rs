//! vodkamodka: the bridge between the VODKA 0.7.1 translator (this crate, as
//! of 0585b40) and the 0.7.5-based host side (`larp-gpu`, `apps/larp`).
//!
//! Everything here is API that 0.7.2 and later added to the translator and
//! that the host side still names. The 0.7.1 translator has none of it: it
//! promotes no binding out of the descriptor tables, packs no shift into a
//! table word, links no reduced mesh signature and knows no RDNA 4 family.
//! So every function here answers "the translator did not do that" with a
//! fixed value, and reads no environment switch. The eight `promoted_*` /
//! `packed_shifts` / `raw_uav_shift_base` fields of [`HostShader`] are always
//! empty, zero or false for a translation; the host side's code for them is
//! dead but still compiles.
//!
//! Nothing here changes what the translator emits. This file is one of
//! [`crate::sources`], so the translation cache's key tells this build from
//! plain 0.7.1 and from the builds before it.

use super::{HostShader, translate, translate_quad_masked};
use crate::ShaderError;

/// Register space of promoted table SRVs, samplers and UAVs (0.7.2+). No
/// 0.7.1 translation declares a binding in it; the value only keeps the host
/// side's (dead) ranges and its replacement sidecar checks well-formed.
pub const PROMOTED_TABLE_SRV_SPACE: u32 = 2;
/// First `b` register of promoted root CBVs (0.7.2+). A 0.7.1 translation's
/// root CBVs at or above it are the title's own root parameters:
/// [`HostShader::promoted_cbvs`] is empty, so the host binds them as such.
pub const PROMOTED_CBV_BASE: u8 = 128;
/// First `t` register of promoted root SRVs (0.7.2+); as [`PROMOTED_CBV_BASE`].
pub const PROMOTED_SRV_BASE: u8 = 128;
/// Bit of a `SLOT_TABLES` word where 0.7.2+ packs a raw view's shift when
/// [`HostShader::packed_shifts`] is set. It never is here: a 0.7.1
/// translation reads its shifts from `t<SLOT_SHIFTS>` and takes the whole
/// table word as the slot, so the host must never set these bits.
pub const SHIFT_PACK_SHIFT: u32 = 28;
/// `RootType::Other` code of the packed shifts of promoted raw views
/// (0.7.2+). Free in 0.7.1 (its codes end at `USER_ZERO`, 0x10a); no
/// translation asks for it.
pub const USER_PROMOTED_SRV_SHIFTS: u32 = 0x10b;
/// The most DWORDs a D3D12 root signature holds (a D3D12 fact, not a
/// translator choice).
pub const ROOT_SIGNATURE_DWORDS: u32 = 64;

impl HostShader {
    /// The promoted table SRVs with a table each, and those of the bundle:
    /// both empty for a translation of this crate.
    pub fn table_srv_split(&self) -> (&[(u8, u8, u32, u8)], &[(u8, u8, u32, u8)]) {
        let n = self.promoted_table_srvs.len();
        let bundled = bundle_len(n, self.promoted_bundle);
        self.promoted_table_srvs.split_at(n - bundled)
    }

    /// The bundle's first register and descriptor count: `None` for a
    /// translation of this crate.
    pub fn bundle_range(&self) -> Option<(u8, u8)> {
        let (_, bundled) = self.table_srv_split();
        let (first, last) = (bundled.first()?.0, bundled.last()?.0);
        Some((first, last.checked_sub(first)?.checked_add(1)?))
    }

    /// Whether any binding of the stage was promoted out of its tables:
    /// false for a translation of this crate.
    pub fn has_promotions(&self) -> bool {
        !(self.promoted_cbvs.is_empty()
            && self.promoted_srvs.is_empty()
            && self.promoted_table_srvs.is_empty()
            && self.promoted_samplers.is_empty()
            && self.promoted_table_uavs.is_empty())
    }
}

/// How many of `n` promoted table SRVs a bundle of `bundle` holds.
fn bundle_len(n: usize, bundle: u8) -> usize {
    let b = usize::from(bundle).min(n);
    if b >= 2 { b } else { 0 }
}

/// The root descriptor tables promoted bindings take, a DWORD each (pure
/// arithmetic the host side's tests use).
pub fn promoted_tables_of(table_srvs: usize, bundle: u8, samplers: usize, table_uavs: usize) -> u32 {
    let bundled = bundle_len(table_srvs, bundle);
    (table_srvs - bundled + usize::from(bundled != 0) + samplers + usize::from(table_uavs != 0)) as u32
}

/// Whether translations promote bindings: never. The host side then also
/// passes over the hand-written replacements that declare promoted bindings
/// of their own (`larp-gpu` `shader_replace`), as it did at 0.7.5 with
/// `LARP_PROMOTE_BINDINGS` off. `LARP_PROMOTE_BINDINGS` is no longer read.
pub fn promote_bindings_enabled() -> bool {
    false
}

/// Whether a stage past its root budget is lowered again with fewer
/// promotions: there are none to give up, so no. `LARP_ROOT_BUDGET_GUARD` is
/// no longer read.
pub fn root_budget_guard() -> bool {
    false
}

/// Runs `f` "with promotion off": every translation is already so, this
/// only runs `f`.
pub fn with_promote_cbvs_disabled<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// 0.7.2+ told the translator of an RDNA 4 host (full fast float math
/// there). The 0.7.1 translator has no such family (its one allowlist is
/// [`super::set_host_rx_9000`], which the host side still calls); this
/// records nothing.
pub fn set_host_rdna4(_on: bool) {}

/// Whether a PCI device id is an RDNA 4 card, for [`set_host_rdna4`]: this
/// fork's one host is an RX 7900 XTX (RDNA 3) and the 0.7.1 translator has
/// no RDNA 4 path to select, so always false.
pub fn rdna4_device(_device: u32) -> bool {
    false
}

/// For the host's log line: whether translations on this (AMD) host are made
/// without fast float math. Read from what the 0.7.1 translator does
/// ([`super::shader_opt`]): on a Radeon outside its RX 9000 allowlist
/// `FAST_FP` and the legacy fast multiply are off unless `LARP_AMD_FAST_FP=1`.
pub fn amd_strict_fp() -> bool {
    super::host_is_amd() && super::shader_opt() & super::FAST_FP == 0
}

/// `LARP_LOOP_EXIT` (0.7.4+): a loop at its iteration limit leaves through
/// the loop's own exit. The 0.7.1 translator returns at the latch, always;
/// the switch is no longer read. Kept for the cache key's fixed byte.
pub fn loop_exit() -> bool {
    false
}

/// `LARP_JOIN_EDGES` (0.7.4+): empty edge blocks left out of the module.
/// The 0.7.1 translator writes them, always; the switch is no longer read.
pub fn join_edges() -> bool {
    false
}

/// 0.7.2+ translates an oversized mesh stage to a form with reduced outputs
/// and links it against its pixel stage when a pipeline is made. The 0.7.1
/// translator only ever makes the full form (`lower.rs` `mesh_prologue`
/// lowers the declared maxima and keeps every output), which is what `cached`
/// already is: nothing to link, `None`.
pub fn link_mesh(
    _original: &[u8],
    _cached: &[u8],
    _pixel: &[u8],
    _lean: bool,
) -> Result<Option<HostShader>, ShaderError> {
    Ok(None)
}

/// The pixel stage for a mesh stage [`link_mesh`] linked. As that never
/// links, the host side never calls this; it answers with the plain
/// translation (the one that matches a full mesh signature) all the same.
pub fn link_pixel(original: &[u8], quad: bool, _lean: bool) -> Result<HostShader, ShaderError> {
    if quad { translate_quad_masked(original) } else { translate(original) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ABI the host side reads off these values: a translation has no
    /// promotion and packs no shift, whatever the environment says.
    #[test]
    fn translations_promote_and_pack_nothing() {
        let s = HostShader {
            stage: crate::native::HwStage::Cs,
            dxil: Vec::new(),
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: vec![PROMOTED_CBV_BASE],
            root_srvs: vec![PROMOTED_SRV_BASE],
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
            promoted_cbvs: Vec::new(),
            promoted_srvs: Vec::new(),
            promoted_table_srvs: Vec::new(),
            promoted_bundle: 0,
            promoted_samplers: Vec::new(),
            promoted_table_uavs: Vec::new(),
            raw_uav_shift_base: 0,
            packed_shifts: false,
        };
        assert!(!s.has_promotions());
        assert!(!s.packed_shifts);
        assert_eq!(s.raw_uav_shift_base, 0);
        assert_eq!(s.promoted_bundle, 0);
        assert_eq!(s.table_srv_split(), (&[][..], &[][..]));
        assert_eq!(s.bundle_range(), None);
        assert!(!promote_bindings_enabled());
        assert!(!root_budget_guard());
        assert_eq!(with_promote_cbvs_disabled(|| 7), 7);
    }

    #[test]
    fn later_translator_features_are_off() {
        assert!(!loop_exit());
        assert!(!join_edges());
        assert!(!rdna4_device(0x7550));
        assert!(!rdna4_device(0x744C));
        // Not an AMD host in tests: no workaround to report.
        assert!(!amd_strict_fp() || super::super::host_is_amd());
    }

    #[test]
    fn promoted_table_arithmetic() {
        assert_eq!(promoted_tables_of(0, 0, 0, 0), 0);
        assert_eq!(promoted_tables_of(5, 3, 2, 2), 6);
    }
}
