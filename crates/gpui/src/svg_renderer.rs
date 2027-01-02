use crate::{
    AssetSource, DevicePixels, IsZero, RenderImage, Result, SharedString, Size, font_name_with_fallbacks, size,
    swap_rgba_pa_to_bgra,
};
use image::Frame;
use resvg::tiny_skia::Pixmap;
use smallvec::SmallVec;
use std::{
    hash::Hash,
    sync::{Arc, OnceLock},
};

/// When rendering SVGs, we render them at twice the size to get a higher-quality result.
pub const SMOOTH_SVG_SCALE_FACTOR: f32 = 2.;

/// Limit pixmap dimensions to avoid texture allocation panics.
const MAX_SIZE: DevicePixels = DevicePixels(8192);

#[derive(Clone, PartialEq, Hash, Eq)]
pub(crate) struct RenderSvgParams {
    pub(crate) path: SharedString,
    pub(crate) size: Size<DevicePixels>,
}

#[derive(Clone)]
/// A struct holding everything necessary to render SVGs.
pub struct SvgRenderer {
    asset_source: Arc<dyn AssetSource>,
    font_db: Arc<OnceLock<Arc<usvg::fontdb::Database>>>,
}

/// A parsed SVG document that can be rasterized at any scale.
///
/// Produced by [`SvgRenderer::parse_svg`] and rasterized by
/// [`SvgRenderer::render_parsed`]. Parsing resolves fonts and converts text
/// to paths, so callers that need to rasterize the same SVG at multiple
/// scales should retain this value to avoid re-paying the parse cost.
pub struct ParsedSvg {
    tree: usvg::Tree,
}

impl ParsedSvg {
    /// The width and height that the document declares, in SVG user units and
    /// before any scaling.
    pub fn intrinsic_size(&self) -> Size<f32> {
        let dimensions = self.tree.size();
        size(dimensions.width(), dimensions.height())
    }
}

/// The font of an SVG `<text>` element, as the values of its presentation attributes.
#[derive(Clone, Copy, Debug)]
pub struct SvgTextFont<'a> {
    /// The `font-family` list.
    pub family: &'a str,
    /// The `font-size`, in pixels.
    pub size: f32,
    /// The `font-weight`.
    pub weight: &'a str,
    /// The `font-style`.
    pub style: &'a str,
}

/// The size in which to render the SVG.
#[derive(Clone, Copy)]
pub enum SvgSize {
    /// An absolute size in device pixels.
    Size(Size<DevicePixels>),
    /// An exact width and height in device pixels.
    ExactSize(Size<DevicePixels>),
    /// A scaling factor to apply to the size provided by the SVG.
    ScaleFactor(f32),
}

impl From<f32> for SvgSize {
    fn from(scale_factor: f32) -> Self {
        Self::ScaleFactor(scale_factor)
    }
}

impl SvgRenderer {
    /// Creates a new SVG renderer with the provided asset source.
    pub fn new(asset_source: Arc<dyn AssetSource>) -> Self {
        Self {
            asset_source,
            font_db: Arc::new(OnceLock::new()),
        }
    }

    /// Creates an SVG renderer with a preconfigured font database (useful in tests).
    pub fn with_font_database(asset_source: Arc<dyn AssetSource>, font_db: usvg::fontdb::Database) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(Arc::new(font_db));
        Self {
            asset_source,
            font_db: Arc::new(cell),
        }
    }

    fn font_db(&self) -> Arc<usvg::fontdb::Database> {
        self.font_db
            .get_or_init(|| {
                let mut fontdb = usvg::fontdb::Database::new();
                let mut loaded_bundled_fonts = false;
                if let Ok(font_paths) = self.asset_source.list("fonts") {
                    for font_path in font_paths {
                        if font_path.ends_with(".ttf")
                            && let Ok(Some(bytes)) = self.asset_source.load(&font_path)
                        {
                            fontdb.load_font_source(usvg::fontdb::Source::Binary(Arc::new(bytes)));
                            loaded_bundled_fonts = true;
                        }
                    }
                }
                fontdb.load_system_fonts();
                if loaded_bundled_fonts {
                    fontdb.set_serif_family(font_name_with_fallbacks(".GramSans", "Fira Sans"));
                    fontdb.set_sans_serif_family(font_name_with_fallbacks(".GramSans", "Fira Sans"));
                    fontdb.set_monospace_family(font_name_with_fallbacks(".GramMono", "Myna"));
                }
                Arc::new(fontdb)
            })
            .clone()
    }

    fn usvg_options(&self) -> usvg::Options<'static> {
        usvg::Options {
            fontdb: self.font_db(),
            image_href_resolver: usvg::ImageHrefResolver {
                resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
                resolve_string: Box::new(|_, _| None),
            },
            ..Default::default()
        }
    }

    /// Parses SVG data into a [`ParsedSvg`] that can be rasterized at any scale.
    /// Images must be embedded as data URLs; file references are ignored.
    pub fn parse_svg(&self, bytes: &[u8]) -> Result<ParsedSvg, usvg::Error> {
        let options = self.usvg_options();
        let tree = usvg::Tree::from_data(bytes, &options)?;
        Ok(ParsedSvg { tree })
    }

    /// Returns the advance of `text` drawn by this renderer as a single line of SVG `<text>`.
    pub fn measure_text_width(&self, text: &str, font: &SvgTextFont<'_>) -> Result<f32, usvg::Error> {
        let mut svg = String::from(
            r#"<svg xmlns="http://www.w3.org/2000/svg"><text xml:space="preserve" text-decoration="underline" font-family=""#,
        );
        push_xml_escaped(&mut svg, font.family);
        svg.push_str(r#"" font-weight=""#);
        push_xml_escaped(&mut svg, font.weight);
        svg.push_str(r#"" font-style=""#);
        push_xml_escaped(&mut svg, font.style);
        let size = font.size;
        svg.push_str(&format!(r#"" font-size="{size}">"#));
        push_xml_escaped(&mut svg, text);
        svg.push_str("</text></svg>");

        let ParsedSvg { tree } = self.parse_svg(svg.as_bytes())?;
        Ok(underline_width(tree.root()))
    }

    /// Rasterizes a previously parsed SVG into an image buffer in BGRA format.
    pub fn render_parsed(&self, svg: &ParsedSvg, size: impl Into<SvgSize>) -> Result<Arc<RenderImage>, usvg::Error> {
        rasterize_image(&svg.tree, size.into(), true).map(Arc::new)
    }

    /// Renders the given bytes into an image buffer.
    pub fn render_single_frame(
        &self,
        bytes: &[u8],
        scale_factor: f32,
        to_brga: bool,
    ) -> Result<Arc<RenderImage>, usvg::Error> {
        let parsed = self.parse_svg(bytes)?;
        rasterize_image(&parsed.tree, SvgSize::ScaleFactor(scale_factor), to_brga).map(Arc::new)
    }

    pub(crate) fn render_alpha_mask(
        &self,
        params: &RenderSvgParams,
        bytes: Option<&[u8]>,
    ) -> Result<Option<(Size<DevicePixels>, Vec<u8>)>> {
        anyhow::ensure!(!params.size.is_zero(), "can't render at a zero size");

        let render_pixmap = |bytes| {
            let parsed = self.parse_svg(bytes)?;
            let pixmap = rasterize_tree(&parsed.tree, SvgSize::Size(params.size), MAX_SIZE)?;

            // Convert the pixmap's pixels into an alpha mask.
            let size = Size::new(
                DevicePixels(pixmap.width() as i32),
                DevicePixels(pixmap.height() as i32),
            );
            let alpha_mask = pixmap.pixels().iter().map(|p| p.alpha()).collect::<Vec<_>>();

            Ok(Some((size, alpha_mask)))
        };

        if let Some(bytes) = bytes {
            render_pixmap(bytes)
        } else if let Some(bytes) = self.asset_source.load(&params.path)? {
            render_pixmap(&bytes)
        } else {
            Ok(None)
        }
    }
}

fn rasterize_image(tree: &usvg::Tree, size: SvgSize, to_bgra: bool) -> Result<RenderImage, usvg::Error> {
    let (size, image_scale_factor) = match size {
        SvgSize::Size(size) => (SvgSize::Size(size), 1.0),
        SvgSize::ExactSize(size) => (SvgSize::ExactSize(size), 1.0),
        SvgSize::ScaleFactor(scale_factor) => (
            SvgSize::ScaleFactor(scale_factor * SMOOTH_SVG_SCALE_FACTOR),
            SMOOTH_SVG_SCALE_FACTOR,
        ),
    };
    let pixmap = rasterize_tree(tree, size, MAX_SIZE)?;
    let mut buffer = image::ImageBuffer::from_raw(pixmap.width(), pixmap.height(), pixmap.take()).unwrap();

    if to_bgra {
        for pixel in buffer.as_chunks_mut::<4>().0 {
            swap_rgba_pa_to_bgra(pixel);
        }
    }

    let mut image = RenderImage::new(SmallVec::from_const([Frame::new(buffer)]));
    image.scale_factor = image_scale_factor;
    Ok(image)
}

fn cap_pixmap_sides(width: f32, height: f32, max_dimension: DevicePixels) -> (f32, f32) {
    let limit = MAX_SIZE.min(max_dimension).0 as f32;
    if width.max(height) <= limit || width <= 0.0 || height <= 0.0 {
        return (width, height);
    }
    if width >= height {
        (limit, (height / width * limit).floor().max(1.0))
    } else {
        ((width / height * limit).floor().max(1.0), limit)
    }
}

fn rasterize_tree(tree: &usvg::Tree, size: SvgSize, max_dimension: DevicePixels) -> Result<Pixmap, usvg::Error> {
    let svg_size = tree.size();
    let (width, height) = match size {
        SvgSize::Size(size) => {
            let scale = size.width.0 as f32 / svg_size.width();
            (svg_size.width() * scale, svg_size.height() * scale)
        }
        SvgSize::ExactSize(size) => (size.width.0 as f32, size.height.0 as f32),
        SvgSize::ScaleFactor(scale) => (svg_size.width() * scale, svg_size.height() * scale),
    };

    if width > MAX_SIZE.0 as f32 {
        log::warn!("Attempted to render pixmap where width ({width}) > MAX_SIZE ({MAX_SIZE:?})");
    }
    if height > MAX_SIZE.0 as f32 {
        log::warn!("Attempted to render pixmap where height ({height}) > MAX_SIZE ({MAX_SIZE:?})");
    }
    let (width, height) = cap_pixmap_sides(width, height, max_dimension);

    // Render the SVG to a pixmap with the specified width and height.
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width as u32, height as u32).ok_or(usvg::Error::InvalidSize)?;

    let transform = resvg::tiny_skia::Transform::from_scale(width / svg_size.width(), height / svg_size.height());

    resvg::render(tree, transform, &mut pixmap.as_mut());

    Ok(pixmap)
}

fn underline_width(group: &usvg::Group) -> f32 {
    group.children().iter().fold(0., |width, node| {
        width
            + match node {
                usvg::Node::Text(text) => text
                    .layouted()
                    .iter()
                    .filter_map(|span| span.underline.as_ref())
                    .fold(0., |width, underline| width + underline.data().bounds().width()),
                usvg::Node::Group(group) => underline_width(group),
                usvg::Node::Path(_) | usvg::Node::Image(_) => 0.,
            }
    })
}

fn push_xml_escaped(xml: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => xml.push_str("&amp;"),
            '<' => xml.push_str("&lt;"),
            '>' => xml.push_str("&gt;"),
            '"' => xml.push_str("&quot;"),
            '\t' | '\n' | '\r' => xml.push(character),
            '\u{0}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {}
            _ => xml.push(character),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRA_SANS_REGULAR: &[u8] = include_bytes!("../../../assets/fonts/fira-sans/FiraSans-Regular.ttf");

    fn test_renderer() -> SvgRenderer {
        let mut fontdb = usvg::fontdb::Database::new();
        fontdb.load_font_data(FIRA_SANS_REGULAR.to_vec());
        fontdb.set_sans_serif_family("Fira Sans");
        SvgRenderer::with_font_database(Arc::new(()), fontdb)
    }

    #[test]
    fn svg_images_only_resolve_inline_data() {
        let renderer = test_renderer();
        let image_count = |href: &str| {
            let document = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
                    <image href="{href}" width="10" height="10"/>
                </svg>"#
            );
            let ParsedSvg { tree } = renderer.parse_svg(document.as_bytes()).unwrap();
            tree.root().children().len()
        };
        assert_eq!(
            image_count("data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="),
            1
        );
        assert_eq!(image_count("/etc/passwd"), 0);
    }

    #[test]
    fn renders_parsed_svg_at_requested_size_and_caps_large_rasters() -> Result<()> {
        let renderer = test_renderer();
        let svg =
            renderer.parse_svg(br#"<svg xmlns="http://www.w3.org/2000/svg" width="24pt" height="12pt"></svg>"#)?;
        let requested_size = Size::new(DevicePixels(24), DevicePixels(12));
        let image = renderer.render_parsed(&svg, SvgSize::ExactSize(requested_size))?;
        assert_eq!(image.size(0), requested_size);

        let big = renderer.parse_svg(br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#)?;
        let capped = renderer.render_parsed(
            &big,
            SvgSize::ExactSize(Size::new(DevicePixels(1), DevicePixels(10_000))),
        )?;
        assert_eq!(capped.size(0), Size::new(DevicePixels(1), DevicePixels(8192)));
        Ok(())
    }

    #[test]
    fn measures_svg_text_width() -> Result<()> {
        let renderer = test_renderer();
        let font = SvgTextFont {
            family: "Fira Sans",
            size: 16.0,
            weight: "normal",
            style: "normal",
        };
        let narrow = renderer.measure_text_width("i", &font)?;
        let wide = renderer.measure_text_width("MMMM", &font)?;
        assert!(narrow > 0.0);
        assert!(wide > narrow);
        assert!(renderer.measure_text_width("<&\"\u{1}>", &font)? > 0.0);
        Ok(())
    }
}
