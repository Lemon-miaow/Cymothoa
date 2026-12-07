use qrcode::QrCode;
use qrcode::render::svg;

pub const APP_CSS: &str = include_str!("style.css");
pub const APP_JS: &str = include_str!("app.js");

/// Encodes a login URL into an inline SVG QR code without external dependencies.
pub fn render_qr_svg(content: &str) -> Option<String> {
    let code = QrCode::new(content.as_bytes()).ok()?;
    let markup = code
        .render::<svg::Color<'_>>()
        .min_dimensions(220, 220)
        .dark_color(svg::Color("#18181b"))
        .light_color(svg::Color("#ffffff"))
        .build();
    let start = markup.find("<svg")?;
    Some(markup[start..].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_svg_qr_for_login_url() {
        let svg = render_qr_svg("https://login.example/p?k=abc&f=1").expect("qr svg");
        assert!(svg.starts_with("<svg"));
        assert!(svg.contains("</svg>"));
    }
}
