//! Parametric optical lens correction descriptors (distortion, TCA, vignetting).
//!
//! Callers may populate these from embedded DNG opcodes, camera MakerNotes, or
//! User-supplied calibration profiles at runtime without bundling CC-BY-SA databases.

/// Radial lens distortion model (mapping undistorted radius `r_u` -> distorted radius `r_d`).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum DistortionModel {
    /// Cubic radial polynomial: `r_d = r_u * (1 - k1 + k1 * r_u^2)`.
    Poly3 { k1: f64 },
    /// Quintic radial polynomial: `r_d = r_u * (1 + k1 * r_u^2 + k2 * r_u^4)`.
    Poly5 { k1: f64, k2: f64 },
    /// 4-term radial polynomial: `r_d = r_u * (a*r_u^3 + b*r_u^2 + c*r_u + (1 - a - b - c))`.
    PtLens { a: f64, b: f64, c: f64 },
    /// Brown-Conrady model (matches DNG Opcode 1 `WarpRectilinear`).
    BrownConrady {
        radial: [f64; 4],
        tangential: [f64; 2],
    },
}

/// Radial vignetting falloff model: `C_corr = C_src / (1 + k1*r^2 + k2*r^4 + k3*r^6)`.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum VignetteModel {
    /// 3-term even polynomial radial attenuation.
    RadialPoly { k1: f64, k2: f64, k3: f64 },
    /// 5-term DNG `FixVignetteRadial` (Opcode 3): `g(r) = 1 + sum(k[i] * r^(2*(i+1)))`.
    DngRadial {
        coeffs: [f64; 5],
        center_x: f64,
        center_y: f64,
    },
}

/// Lateral (transverse) chromatic aberration model relative to green channel.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum TcaModel {
    /// Linear radial scaling of red and blue planes.
    Linear { kr: f64, kb: f64 },
    /// Cubic radial polynomial: `r_d = r_u * (b * r_u^2 + c * r_u + v)`.
    Poly3 { red: [f64; 3], blue: [f64; 3] },
}

/// Combined optional optical lens corrections passed to the development pipeline.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct LensCorrection {
    pub distortion: Option<DistortionModel>,
    pub vignette: Option<VignetteModel>,
    pub tca: Option<TcaModel>,
}
