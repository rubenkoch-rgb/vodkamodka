//! Samplers as the host describes them, from the console's sampler
//! description (`CreateSamplerX`), which names the hardware's sampler
//! fields. (Immediate samplers in shader code come decoded with the
//! translation.)

use windows::Win32::Graphics::Direct3D12::*;

fn requested_level(value: &str) -> u32 {
    match value.trim() {
        "2" => 2,
        "4" => 4,
        "8" => 8,
        "16" => 16,
        _ => 0,
    }
}

/// One policy per device lifetime. Static sampler places and root signatures
/// must agree with the descriptors created later by the title.
pub(crate) fn anisotropy() -> u32 {
    static LEVEL: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| {
        // Fixed on this fork: 16x unless asked otherwise (`LARP_ANISOTROPY=0` turns it off).
        let level = requested_level(&std::env::var("LARP_ANISOTROPY").unwrap_or_else(|_| "16".to_owned()));
        if level != 0 {
            tracing::info!(level, "LARP_ANISOTROPY: enabled for wrapping, mip-filtered textures");
        }
        level
    })
}

/// Repeating UVs and a mip chain are a heuristic for surface textures.
/// Preserve comparison/reduction filters, point taps, UI clamp and fixed
/// mips. MaxAnisotropy is ignored for plain trilinear filtering.
pub(crate) fn raise_filter(
    level: u32,
    filter: u32,
    uv: [u32; 2],
    current: u32,
    comparison: u32,
    lod: [f32; 2],
) -> bool {
    // (An infinite bound reaches here clamped to the largest float ([`finite_lod`]): still not
    // taken, as before.)
    let bounded = |l: f32| l.is_finite() && l.abs() < D3D12_FLOAT32_MAX;
    level != 0
        && (filter == 0x15 || (matches!(filter, 0x54 | 0x55) && current < level))
        && uv == [1, 1]
        && matches!(comparison, 1 | 8)
        && bounded(lod[0])
        && bounded(lod[1])
        && lod[1] - lod[0] >= 1.0
}

pub(crate) fn filtered(mut desc: D3D12_SAMPLER_DESC) -> D3D12_SAMPLER_DESC {
    let level = anisotropy();
    if level != 0 && raise_filter(
        level,
        desc.Filter.0 as u32,
        [desc.AddressU.0 as u32, desc.AddressV.0 as u32],
        desc.MaxAnisotropy,
        desc.ComparisonFunc.0 as u32,
        [desc.MinLOD, desc.MaxLOD],
    ) {
        // (An anisotropic sampler keeps its mip filter: point mips stay point.)
        if desc.Filter.0 as u32 == 0x15 {
            desc.Filter = D3D12_FILTER_ANISOTROPIC;
        }
        desc.MaxAnisotropy = level;
    }
    desc
}

/// The fields both forms share.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Fields {
    /// Point 0, bilinear 1, anisotropic point 2, anisotropic bilinear 3.
    mag: u32,
    min: u32,
    /// None 0, point 1, linear 2.
    mip: u32,
    /// Plain 0, minimum 1, maximum 2.
    mode: u32,
    /// Host address modes.
    address: [u32; 3],
    anisotropy: u32,
    /// Host comparison function.
    compare: u32,
    min_lod: f32,
    max_lod: f32,
    bias: f32,
    border: [f32; 4],
}

impl Fields {
    /// The host's description of these fields, every one in the range D3D12 takes
    /// (ported from `larpcity/larp#6531`, GPL-3.0-or-later).
    ///
    /// `aniso_point_mip`: whether the host filters anisotropically with point mips
    /// ([`aniso_point_mip`]).
    fn host(&self, aniso_point_mip: bool) -> D3D12_SAMPLER_DESC {
        let linear = |f: u32| u32::from(f == 1 || f == 3);
        let aniso = self.mag >= 2 || self.min >= 2;
        // The console compares when the instruction says so, with the
        // sampler's function; the host needs a comparison sampler for that.
        // A sampler given a real test (less ... greater-or-equal) is one;
        // never, always and none are plain samplers.
        const LESS: u32 = 2;
        const GREATER_EQUAL: u32 = 7;
        let compares = (LESS..=GREATER_EQUAL).contains(&self.compare);
        let reduction = match self.mode {
            1 => 2,
            2 => 3,
            _ => u32::from(compares),
        };
        let filter = if aniso {
            // Anisotropic with point mips where the host takes it
            // (`D3D12_OPTIONS19::AnisoFilterWithPointMipSupported`); else with
            // linear mips (`0x55`), the nearest filter every host takes.
            0x54 | u32::from(self.mip == 2 || !aniso_point_mip)
        } else {
            linear(self.min) << 4 | linear(self.mag) << 2 | u32::from(self.mip == 2)
        };
        let min_lod = finite_lod(self.min_lod, 0.0);
        // Without a mip filter the console samples `min_lod` only; else a
        // range the title gave upside down is the one level `min_lod`.
        let max_lod = if self.mip == 0 {
            min_lod
        } else {
            finite_lod(self.max_lod, min_lod).max(min_lod)
        };
        D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER((reduction << 7 | filter) as i32),
            AddressU: address_mode(self.address[0]),
            AddressV: address_mode(self.address[1]),
            AddressW: address_mode(self.address[2]),
            // Tequila 94e3ef8: leave LARP_MIP_BIAS to the shared host policy.
            // (Already finite and in D3D12's range: [`level_bias`].)
            MipLODBias: self.bias,
            MaxAnisotropy: if aniso {
                self.anisotropy.clamp(1, 16)
            } else {
                1
            },
            // A comparison sampler's function; a plain or min/max sampler's is not read.
            ComparisonFunc: if reduction == 1 {
                comparison_func(self.compare)
            } else {
                D3D12_COMPARISON_FUNC_NEVER
            },
            BorderColor: self.border.map(border_component),
            MinLOD: min_lod,
            MaxLOD: max_lod,
        }
    }
}

/// Asks `device` for `D3D12_OPTIONS19::AnisoFilterWithPointMipSupported`. A
/// runtime that does not know `D3D12_FEATURE_D3D12_OPTIONS19` fails the
/// query, which means no.
fn query_aniso_point_mip(device: &ID3D12Device) -> bool {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS19::default();
    // SAFETY: a live device; `options` is the query's own type and size.
    unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS19,
            (&raw mut options).cast(),
            size_of_val(&options) as u32,
        )
    }
    .is_ok()
        && options.AnisoFilterWithPointMipSupported.as_bool()
}

/// Whether the host device filters anisotropically with point mips
/// (`D3D12_OPTIONS19`, optional): asked once, of the first device given.
/// Ported from `larpcity/larp#6531` (GPL-3.0-or-later).
pub(crate) fn aniso_point_mip(device: &ID3D12Device) -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let supported = query_aniso_point_mip(device);
        tracing::info!(supported, "samplers: anisotropic filtering with point mips (D3D12_OPTIONS19)");
        supported
    })
}

/// A console address mode (`1..=5`, the host's numbering) as the host's;
/// any other value clamps.
fn address_mode(mode: u32) -> D3D12_TEXTURE_ADDRESS_MODE {
    match mode {
        1..=5 => D3D12_TEXTURE_ADDRESS_MODE(mode as i32),
        _ => D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
    }
}

/// A console comparison function (`1..=8`, the host's numbering) as the
/// host's; any other value never passes.
fn comparison_func(func: u32) -> D3D12_COMPARISON_FUNC {
    match func {
        1..=8 => D3D12_COMPARISON_FUNC(func as i32),
        _ => D3D12_COMPARISON_FUNC_NEVER,
    }
}

/// A level bound D3D12 takes: `fallback` for NaN, infinities clamped to the
/// largest finite float.
fn finite_lod(value: f32, fallback: f32) -> f32 {
    if value.is_nan() {
        fallback
    } else {
        value.clamp(-D3D12_FLOAT32_MAX, D3D12_FLOAT32_MAX)
    }
}

/// A border colour component D3D12 takes: 0 for NaN, else clamped to `[0, 1]`.
fn border_component(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(D3D12_MIN_BORDER_COLOR_COMPONENT, D3D12_MAX_BORDER_COLOR_COMPONENT)
    }
}

/// LOD_BIAS_SEC is a signed 1.4 field. Decode it before the optional
/// host-wide adjustment in mip_bias. Preserve a lone primary bias bitwise.
fn level_bias(primary: f32, secondary: f32) -> f32 {
    let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
    let primary = finite(primary);
    let secondary = finite(secondary).clamp(-2.0, 31.0 / 16.0);
    let sum = if secondary == 0.0 { primary } else { primary + secondary };
    sum.clamp(D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MAX)
}

/// The console's sampler description (27 words): flags, magnification,
/// minification, mip and depth filters, filter mode, three address modes,
/// minimum and maximum LOD, LOD bias, secondary bias, anisotropy, its bias
/// and threshold, comparison, border color, then tuning words.
///
/// `aniso_point_mip`: as [`aniso_point_mip`] says of the host.
pub(crate) fn console(words: &[u32; 27], aniso_point_mip: bool) -> D3D12_SAMPLER_DESC {
    let f = |i: usize| f32::from_bits(words[i]);
    Fields {
        mag: words[1],
        min: words[2],
        mip: words[3],
        mode: words[5],
        address: [words[6], words[7], words[8]],
        min_lod: f(9),
        max_lod: f(10),
        bias: level_bias(f(11), f(12)),
        anisotropy: words[13],
        compare: words[16],
        border: [f(17), f(18), f(19), f(20)],
    }
    .host(aniso_point_mip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtering_is_opt_in_and_never_weakens_existing_anisotropy() {
        for value in ["", "1", "3", "0", "16x", "32", "-1"] {
            assert_eq!(requested_level(value), 0);
        }
        for level in [2, 4, 8, 16] {
            assert_eq!(requested_level(&level.to_string()), level);
            assert!(raise_filter(level, 0x15, [1, 1], 16, 1, [0.0, 12.0]));
            assert!(raise_filter(level, 0x55, [1, 1], 1, 8, [0.0, 12.0]));
            assert!(!raise_filter(level, 0x55, [1, 1], 16, 1, [0.0, 12.0]));
        }
        assert!(!raise_filter(0, 0x15, [1, 1], 1, 1, [0.0, 12.0]));
        for filter in [0, 0x14, 0x95, 0xd5, 0x115, 0x1d5] {
            assert!(!raise_filter(16, filter, [1, 1], 1, 1, [0.0, 12.0]));
        }
        for lod in [[2.0, 2.0], [1.0, 0.0], [0.0, 0.5], [f32::NAN, 4.0]] {
            assert!(!raise_filter(16, 0x15, [1, 1], 1, 1, lod));
        }
        assert!(!raise_filter(16, 0x15, [1, 1], 1, 4, [0.0, 4.0]));
        assert!(!raise_filter(16, 0x15, [1, 3], 1, 1, [0.0, 4.0]));
        assert!(!raise_filter(16, 0x15, [3, 1], 1, 1, [0.0, 4.0]));
    }

    #[test]
    fn console_combines_the_two_bias_words_before_host_policy() {
        let mut words = [0; 27];
        for (primary, secondary, expected) in [
            (0.0f32, -1.5f32, -1.5),
            (-0.25, -2.0, -2.25),
            (1.0, 3.0, 2.9375),
            (f32::NAN, -4.0, -2.0),
            (0.5, f32::INFINITY, 0.5),
            (15.0, 1.0, super::D3D12_MIP_LOD_BIAS_MAX),
            (-15.0, -2.0, super::D3D12_MIP_LOD_BIAS_MIN),
        ] {
            words[11] = primary.to_bits();
            words[12] = secondary.to_bits();
            assert_eq!(console(&words, false).MipLODBias, expected);
        }
    }

    #[test]
    fn console_passes_title_bias_to_the_shared_policy_unchanged() {
        let mut words = [0; 27];
        words[10] = 8.0f32.to_bits();
        for filters in [[1, 1, 2], [3, 3, 2], [0, 0, 1], [1, 1, 0]] {
            words[1..=3].copy_from_slice(&filters);
            for bias in [-1.5f32, -0.0, 0.5] {
                words[11] = bias.to_bits();
                assert_eq!(console(&words, false).MipLODBias.to_bits(), words[11]);
            }
        }
    }

    // The tests below are ported from `larpcity/larp#6531` (GPL-3.0-or-later).

    #[test]
    fn console_descriptions_decode() {
        let mut w = [0u32; 27];
        w[1] = 1; // bilinear magnification
        w[2] = 0; // point minification
        w[3] = 2; // linear mips
        w[6..9].copy_from_slice(&[3, 3, 3]);
        w[10] = 1000.0f32.to_bits();
        let d = console(&w, true);
        assert_eq!(d.Filter.0, 0x5, "min point, mag and mip linear");
        assert_eq!(d.AddressW, D3D12_TEXTURE_ADDRESS_MODE_CLAMP);
        assert_eq!(d.MaxLOD, 1000.0);
        w[16] = 4;
        assert_eq!(console(&w, true).Filter.0, 0x85);
        assert_eq!(console(&w, true).ComparisonFunc, D3D12_COMPARISON_FUNC_LESS_EQUAL);
        w[16] = 1;
        assert_eq!(console(&w, true).Filter.0, 0x5);
        w[16] = 8;
        assert_eq!(console(&w, true).Filter.0, 0x5);
        assert_eq!(console(&w, true).ComparisonFunc, D3D12_COMPARISON_FUNC_NEVER);
    }

    #[test]
    fn anisotropic_samplers_keep_point_mips_where_the_host_can() {
        let mut w = [0u32; 27];
        w[1] = 3;
        w[2] = 3;
        w[13] = 8;
        for (mip, supported, filter) in [
            (1, true, 0x54),
            (1, false, 0x55),
            (2, true, 0x55),
            (2, false, 0x55),
            (0, true, 0x54),
            (0, false, 0x55),
        ] {
            w[3] = mip;
            let d = console(&w, supported);
            assert_eq!(d.Filter.0, filter, "mip filter {mip}, point-mip support {supported}");
            assert_eq!(d.MaxAnisotropy, 8);
        }
        w[3] = 1;
        w[16] = 4;
        assert_eq!(console(&w, true).Filter.0, 0xd4);
        assert_eq!(console(&w, false).Filter.0, 0xd5);
        w[16] = 0;
        w[5] = 2;
        assert_eq!(console(&w, true).Filter.0, 0x1d4);
        assert_eq!(console(&w, false).Filter.0, 0x1d5);
        w[5] = 1;
        assert_eq!(console(&w, true).Filter.0, 0x154);
        assert_eq!(console(&w, false).Filter.0, 0x155);
    }

    #[test]
    fn opt_in_anisotropy_raises_a_point_mip_anisotropic_sampler_and_keeps_its_mips() {
        for filter in [0x54u32, 0x55] {
            assert!(raise_filter(16, filter, [1, 1], 2, 1, [0.0, 12.0]));
            assert!(!raise_filter(16, filter, [1, 1], 16, 1, [0.0, 12.0]));
        }
        // An infinite bound, clamped to the largest float, is not taken (as before the clamp).
        assert!(!raise_filter(16, 0x15, [1, 1], 1, 1, [0.0, D3D12_FLOAT32_MAX]));
        assert!(!raise_filter(16, 0x15, [1, 1], 1, 1, [-D3D12_FLOAT32_MAX, 4.0]));
    }

    #[test]
    fn mip_none_clamps_to_min_lod_and_inverted_lod_range_clamps() {
        let mut w = [0u32; 27];
        w[3] = 0;
        w[9] = 3.0f32.to_bits();
        w[10] = 8.0f32.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (3.0, 3.0));

        w[9] = f32::NAN.to_bits();
        w[10] = 8.0f32.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (0.0, 0.0));

        w[9] = f32::INFINITY.to_bits();
        w[10] = 8.0f32.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (D3D12_FLOAT32_MAX, D3D12_FLOAT32_MAX));

        w[3] = 2;
        w[9] = 4.0f32.to_bits();
        w[10] = 1.0f32.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (4.0, 4.0));

        w[9] = f32::NAN.to_bits();
        w[10] = f32::INFINITY.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (0.0, D3D12_FLOAT32_MAX));

        w[9] = 2.5f32.to_bits();
        w[10] = f32::NAN.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (2.5, 2.5));

        w[9] = f32::NEG_INFINITY.to_bits();
        w[10] = f32::NEG_INFINITY.to_bits();
        let d = console(&w, true);
        assert_eq!((d.MinLOD, d.MaxLOD), (-D3D12_FLOAT32_MAX, -D3D12_FLOAT32_MAX));
    }

    #[test]
    fn address_and_comparison_stay_in_host_bounds() {
        let mut w = [0u32; 27];
        w[6..9].copy_from_slice(&[0, 6, 3]);
        w[16] = 99;
        let d = console(&w, true);
        assert_eq!([d.AddressU, d.AddressV, d.AddressW], [D3D12_TEXTURE_ADDRESS_MODE_CLAMP; 3]);
        assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_NEVER);

        // A min/max sampler reads no comparison function.
        w[5] = 1;
        w[16] = 4;
        let d = console(&w, true);
        assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_NEVER);

        w[5] = 0;
        w[6..9].copy_from_slice(&[1, 4, 5]);
        let d = console(&w, true);
        assert_eq!(
            [d.AddressU, d.AddressV, d.AddressW],
            [
                D3D12_TEXTURE_ADDRESS_MODE_WRAP,
                D3D12_TEXTURE_ADDRESS_MODE_BORDER,
                D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE,
            ]
        );
        assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_LESS_EQUAL);
    }

    #[test]
    fn comparison_func_rejects_out_of_range_values() {
        assert_eq!(comparison_func(0), D3D12_COMPARISON_FUNC_NEVER);
        for valid in 1..=8 {
            assert_eq!(comparison_func(valid), D3D12_COMPARISON_FUNC(valid as i32));
        }
        assert_eq!(comparison_func(9), D3D12_COMPARISON_FUNC_NEVER);
        assert_eq!(comparison_func(u32::MAX), D3D12_COMPARISON_FUNC_NEVER);

        let mut w = [0u32; 27];
        for valid_compare in 2..=7 {
            w[16] = valid_compare;
            let d = console(&w, true);
            assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC(valid_compare as i32));
            assert_eq!((d.Filter.0 >> 7) & 3, 1, "compare={valid_compare} must select comparison reduction");
        }
        for invalid in [0u32, 1, 8, 9, 10, u32::MAX] {
            w[16] = invalid;
            let d = console(&w, true);
            assert_eq!(d.ComparisonFunc, D3D12_COMPARISON_FUNC_NEVER);
            assert_eq!((d.Filter.0 >> 7) & 3, 0, "compare={invalid} must not set comparison reduction");
        }
    }

    #[test]
    fn border_color_components_sanitize_nan_inf_and_out_of_range() {
        let mut w = [0u32; 27];
        w[6..9].copy_from_slice(&[4, 4, 4]);
        for (i, value) in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY, 2.5].into_iter().enumerate() {
            w[17 + i] = value.to_bits();
        }
        let d = console(&w, true);
        assert_eq!([d.AddressU, d.AddressV, d.AddressW], [D3D12_TEXTURE_ADDRESS_MODE_BORDER; 3]);
        assert_eq!(d.BorderColor, [0.0, 0.0, 1.0, 1.0]);

        for (i, value) in [-0.25f32, 0.0, 0.5, 1.0].into_iter().enumerate() {
            w[17 + i] = value.to_bits();
        }
        let d = console(&w, true);
        assert_eq!(d.BorderColor, [0.0, 0.0, 0.5, 1.0]);
    }

    #[test]
    fn max_anisotropy_clamps_boundary_values() {
        let mut w = [0u32; 27];
        w[1] = 3;
        w[2] = 3;
        for (raw, expected) in [(0, 1), (1, 1), (16, 16), (17, 16)] {
            w[13] = raw;
            assert_eq!(console(&w, true).MaxAnisotropy, expected, "anisotropic raw anisotropy {raw}");
        }
        w[1] = 1;
        w[2] = 1;
        w[13] = 16;
        assert_eq!(console(&w, true).MaxAnisotropy, 1);
    }
}
