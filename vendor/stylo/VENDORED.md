# Vendored Stylo

- Published crate: `stylo` 0.24.0 from crates.io
- Upstream repository: <https://github.com/servo/stylo>
- Upstream source revision: `32359dc3f17780ee269980cb7a3a7f8597a1dc0e` (`.cargo_vcs_info.json`)
- Published crate archive SHA-256: `bcaf37ee278f57db8274561000dd859cb94d82871fbfde34bbf3045914855376` (matches `Cargo.lock`)
- License: MPL-2.0, declared by the published crate manifest; `LICENSE-MPL-2.0` contains the complete license text.

Local prototype patch: `device/servo.rs::is_dark_color_scheme` selects the light system-color palette when `color-scheme` supports neither `light` nor `dark`. A single supported scheme still selects that scheme, and a `light dark` list still follows the device preference. The device preference itself is unchanged, so media queries continue to see the user's dark preference.

Upstream rationale: `normal` leaves the used scheme to the browser defaults. This TUI keeps an unstyled or `normal` page canvas light even when the user's preference is dark, so system colors such as `CanvasText` must use the same light default for readable contrast. Keeping the device preference intact preserves `prefers-color-scheme: dark` for authors who use that media query.
