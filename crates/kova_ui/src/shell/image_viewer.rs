//! Lightweight native GPU image previewer for `.png`, `.jpg`/`.jpeg`, `.webp`, `.gif`, `.bmp`,
//! `.ico`, and `.svg` files hosted as regular tabs in the center editor pane.
//!
//! Uses GPUI's built-in `gpui::img` + per-tab `RetainAllImageCache` so zero memory is allocated
//! until an image tab is opened, and GPU textures are freed automatically the moment the tab closes.

use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, ClickEvent, Context, Entity, InteractiveElement as _, IntoElement as _,
    MouseButton, MouseDownEvent, ObjectFit, ParentElement as _, RetainAllImageCache, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window, div, img, px,
};

use super::{Palette, WorkspaceShell};
use crate::dock::{PaneId, TabId};
use crate::theme::KovaTheme;

const ZOOM_STEPS: &[u16] = &[25, 50, 75, 100, 125, 150, 200, 300, 400];

/// Zoom mode for an open image preview tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum ImageZoomMode {
    /// Scale down to fit within the editor pane without upscaling smaller images.
    #[default]
    Fit,
    /// Fixed zoom percentage (e.g. `100` = 1:1 logical pixels).
    Percent(u16),
}

impl ImageZoomMode {
    pub(super) fn label(self) -> String {
        match self {
            Self::Fit => "Fit".to_owned(),
            Self::Percent(pct) => format!("{pct}%"),
        }
    }

    pub(super) fn zoom_in(self) -> Self {
        let current = match self {
            Self::Fit => 100,
            Self::Percent(p) => p,
        };
        let next = ZOOM_STEPS
            .iter()
            .copied()
            .find(|&step| step > current)
            .unwrap_or(400);
        Self::Percent(next)
    }

    pub(super) fn zoom_out(self) -> Self {
        let current = match self {
            Self::Fit => 100,
            Self::Percent(p) => p,
        };
        let prev = ZOOM_STEPS
            .iter()
            .rev()
            .copied()
            .find(|&step| step < current)
            .unwrap_or(25);
        Self::Percent(prev)
    }
}

/// Per-tab state for an image preview hosted in [`super::PaneState`].
pub(super) struct ImageTabState {
    pub(super) abs_path: PathBuf,
    pub(super) format_label: &'static str,
    pub(super) file_size_bytes: u64,
    pub(super) dimensions: Option<(u32, u32)>,
    pub(super) zoom: ImageZoomMode,
    /// When `true`, displays a high-contrast neutral backdrop behind transparent PNG/SVG images.
    pub(super) show_chessboard: bool,
    /// Per-tab GPU image cache; drops GPU textures automatically when the tab closes.
    pub(super) cache: Entity<RetainAllImageCache>,
}

/// Returns `true` when `path` has a supported raster/vector image extension for previewing.
#[must_use]
pub(super) fn is_image_preview_path(path: &Path) -> bool {
    image_format_label(path).is_some()
}

fn image_format_label(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("PNG"),
        "jpg" | "jpeg" => Some("JPEG"),
        "webp" => Some("WEBP"),
        "gif" => Some("GIF"),
        "bmp" => Some("BMP"),
        "ico" => Some("ICO"),
        "svg" => Some("SVG"),
        _ => None,
    }
}

/// Reads natural `(width, height)` cheaply from PNG/GIF/BMP/JPEG headers without decoding pixels.
fn probe_image_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let mut buf = vec![0u8; 65_536];
    let n = file.read(&mut buf).ok()?;
    let data = &buf[..n];

    // PNG: 8-byte signature + IHDR chunk (width at 16..20, height at 20..24, big-endian).
    if data.len() >= 24 && &data[0..8] == b"\x89PNG\r\n\x1a\n" {
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        return (w > 0 && h > 0).then_some((w, h));
    }

    // GIF: "GIF87a" / "GIF89a" + little-endian u16 width/height at 6..10.
    if data.len() >= 10 && (&data[0..6] == b"GIF87a" || &data[0..6] == b"GIF89a") {
        let w = u32::from(u16::from_le_bytes([data[6], data[7]]));
        let h = u32::from(u16::from_le_bytes([data[8], data[9]]));
        return (w > 0 && h > 0).then_some((w, h));
    }

    // BMP: "BM" + little-endian i32 width/height at 18..26.
    if data.len() >= 26 && &data[0..2] == b"BM" {
        let w = i32::from_le_bytes([data[18], data[19], data[20], data[21]]).unsigned_abs();
        let h = i32::from_le_bytes([data[22], data[23], data[24], data[25]]).unsigned_abs();
        return (w > 0 && h > 0).then_some((w, h));
    }

    // JPEG: scan SOF0/SOF1/SOF2 markers (0xFF 0xC0..0xC3) for big-endian height/width.
    if data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8 {
        return probe_jpeg_dimensions(data);
    }

    None
}

fn probe_jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2usize;
    while i + 4 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([data[i], data[i + 1]]));
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB
        );
        if is_sof && seg_len >= 7 {
            let h = u32::from(u16::from_be_bytes([data[i + 3], data[i + 4]]));
            let w = u32::from(u16::from_be_bytes([data[i + 5], data[i + 6]]));
            return (w > 0 && h > 0).then_some((w, h));
        }
        i += seg_len;
    }
    None
}

#[allow(
    clippy::cast_precision_loss,
    reason = "file size byte counts convert cleanly to KB/MB display labels"
)]
fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

impl WorkspaceShell {
    /// Opens or focuses an image preview tab in the active center editor pane.
    pub(super) fn open_image_tab(
        &mut self,
        rel_path: &Path,
        abs_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let existing_pane = self.panes.iter().find_map(|(&pane_id, pane)| {
            pane.tabs
                .find_by_path(rel_path)
                .map(|tab| (pane_id, tab.id))
        });

        let target_pane = if let Some((pane_id, tab_id)) = existing_pane {
            if let Some(pane) = self.panes.get_mut(&pane_id) {
                pane.tabs.select_tab(tab_id);
                if let Some(entry) = pane.image_views.get_mut(&tab_id) {
                    entry.abs_path = abs_path;
                }
            }
            pane_id
        } else {
            let title = rel_path
                .file_name()
                .and_then(|n| n.to_str())
                .map_or_else(|| rel_path.display().to_string(), str::to_owned);
            let format_label = image_format_label(&abs_path).unwrap_or("IMG");
            let file_size_bytes = std::fs::metadata(&abs_path).map_or(0, |m| m.len());
            let dimensions = probe_image_dimensions(&abs_path);
            let cache = RetainAllImageCache::new(cx);
            let pane_id = self.active_pane;
            if let Some(pane) = self.panes.get_mut(&pane_id) {
                let tab_id = pane.tabs.open_or_focus(Some(rel_path), title, format_label);
                pane.image_views.insert(
                    tab_id,
                    ImageTabState {
                        abs_path,
                        format_label,
                        file_size_bytes,
                        dimensions,
                        zoom: ImageZoomMode::Fit,
                        show_chessboard: false,
                        cache,
                    },
                );
            }
            pane_id
        };

        self.record_recent_file(rel_path);
        self.set_active_pane(target_pane, cx);
        self.focus_active_editor(window, cx);
        cx.notify();
    }

    pub(super) fn update_image_zoom(
        &mut self,
        pane_id: PaneId,
        tab_id: TabId,
        next: ImageZoomMode,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(entry) = self
            .panes
            .get_mut(&pane_id)
            .and_then(|pane| pane.image_views.get_mut(&tab_id))
        {
            entry.zoom = next;
            cx.notify();
        }
    }

    pub(super) fn toggle_image_chessboard(
        &mut self,
        pane_id: PaneId,
        tab_id: TabId,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(entry) = self
            .panes
            .get_mut(&pane_id)
            .and_then(|pane| pane.image_views.get_mut(&tab_id))
        {
            entry.show_chessboard = !entry.show_chessboard;
            cx.notify();
        }
    }

    #[allow(
        clippy::too_many_lines,
        clippy::cast_precision_loss,
        reason = "renders image preview toolbar, zoom controls, and GPU image canvas"
    )]
    pub(super) fn render_image_viewer(
        pane_id: PaneId,
        tab_id: TabId,
        state: &ImageTabState,
        p: Palette,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let canvas_bg = super::hsla_from_rgba(cx.global::<KovaTheme>().surfaces().canvas);
        let meta = match state.dimensions {
            Some((w, h)) => format!(
                "{} · {w} × {h} px · {}",
                state.format_label,
                format_file_size(state.file_size_bytes)
            ),
            None => format!(
                "{} · {}",
                state.format_label,
                format_file_size(state.file_size_bytes)
            ),
        };

        let zoom_out_mode = state.zoom.zoom_out();
        let zoom_in_mode = state.zoom.zoom_in();
        let is_fit = matches!(state.zoom, ImageZoomMode::Fit);
        let is_100 = matches!(state.zoom, ImageZoomMode::Percent(100));

        let toolbar = div()
            .h(px(30.0))
            .w_full()
            .flex_none()
            .px(px(12.0))
            .bg(p.island)
            .border_b_1()
            .border_color(p.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(11.0))
            .child(div().text_color(p.text_secondary).child(meta))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        zoom_button(
                            format!("img-zoom-out-{}-{}", pane_id.0, tab_id.0),
                            "−",
                            false,
                            p,
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _window, cx| {
                                this.update_image_zoom(pane_id, tab_id, zoom_out_mode, cx);
                            },
                        )),
                    )
                    .child(
                        div()
                            .min_w(px(42.0))
                            .flex()
                            .justify_center()
                            .text_color(p.text_primary)
                            .child(state.zoom.label()),
                    )
                    .child(
                        zoom_button(
                            format!("img-zoom-in-{}-{}", pane_id.0, tab_id.0),
                            "+",
                            false,
                            p,
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _window, cx| {
                                this.update_image_zoom(pane_id, tab_id, zoom_in_mode, cx);
                            },
                        )),
                    )
                    .child(
                        zoom_button(
                            format!("img-zoom-fit-{}-{}", pane_id.0, tab_id.0),
                            "Fit",
                            is_fit,
                            p,
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _window, cx| {
                                this.update_image_zoom(pane_id, tab_id, ImageZoomMode::Fit, cx);
                            },
                        )),
                    )
                    .child(
                        zoom_button(
                            format!("img-zoom-100-{}-{}", pane_id.0, tab_id.0),
                            "100%",
                            is_100,
                            p,
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _window, cx| {
                                this.update_image_zoom(
                                    pane_id,
                                    tab_id,
                                    ImageZoomMode::Percent(100),
                                    cx,
                                );
                            },
                        )),
                    )
                    .child(
                        zoom_button(
                            format!("img-chessboard-{}-{}", pane_id.0, tab_id.0),
                            "▦",
                            state.show_chessboard,
                            p,
                        )
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _window, cx| {
                                this.toggle_image_chessboard(pane_id, tab_id, cx);
                            },
                        )),
                    ),
            );

        let fallback_color = p.text_muted;
        let path_display = state.abs_path.display().to_string();
        let base_img = img(state.abs_path.clone())
            .image_cache(&state.cache)
            .with_fallback(move || {
                div()
                    .text_size(px(12.0))
                    .text_color(fallback_color)
                    .child(format!("Unable to decode image: {path_display}"))
                    .into_any_element()
            });
        let img_backdrop = if state.show_chessboard {
            gpui::hsla(0.0, 0.0, 0.84, 1.0)
        } else {
            canvas_bg
        };

        let canvas = match state.zoom {
            ImageZoomMode::Fit => div()
                .id(SharedString::from(format!(
                    "img-canvas-fit-{}-{}",
                    pane_id.0, tab_id.0
                )))
                .flex_1()
                .size_full()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .p(px(20.0))
                .bg(canvas_bg)
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_image_context_menu(pane_id, tab_id, event.position, window, cx);
                    }),
                )
                .child(
                    div()
                        .max_w_full()
                        .max_h_full()
                        .bg(img_backdrop)
                        .border_1()
                        .border_color(if state.show_chessboard {
                            p.border_focus
                        } else {
                            p.border_subtle
                        })
                        .child(
                            base_img
                                .object_fit(ObjectFit::ScaleDown)
                                .max_w_full()
                                .max_h_full(),
                        ),
                )
                .into_any_element(),
            ImageZoomMode::Percent(pct) => {
                let scale = f32::from(pct) / 100.0;
                let sized_img = if let Some((w, h)) = state.dimensions {
                    base_img
                        .object_fit(ObjectFit::Contain)
                        .w(px(w as f32 * scale))
                        .h(px(h as f32 * scale))
                        .flex_none()
                } else {
                    base_img
                        .object_fit(ObjectFit::ScaleDown)
                        .max_w_full()
                        .max_h_full()
                };
                div()
                    .id(SharedString::from(format!(
                        "img-scroll-{}-{}",
                        pane_id.0, tab_id.0
                    )))
                    .flex_1()
                    .size_full()
                    .min_w(px(0.0))
                    .min_h(px(0.0))
                    .p(px(20.0))
                    .bg(canvas_bg)
                    .overflow_scroll()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.open_image_context_menu(
                                pane_id,
                                tab_id,
                                event.position,
                                window,
                                cx,
                            );
                        }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .bg(img_backdrop)
                            .border_1()
                            .border_color(if state.show_chessboard {
                                p.border_focus
                            } else {
                                p.border_subtle
                            })
                            .child(sized_img),
                    )
                    .into_any_element()
            }
        };

        div()
            .flex_1()
            .size_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(toolbar)
            .child(canvas)
            .into_any_element()
    }
}

fn zoom_button(
    id: String,
    label: &'static str,
    active: bool,
    p: Palette,
) -> gpui::Stateful<gpui::Div> {
    let el = div()
        .id(SharedString::from(id))
        .h(px(20.0))
        .px(px(6.0))
        .rounded(px(4.0))
        .border_1()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(11.0))
        .child(label);
    if active {
        el.bg(p.active)
            .border_color(p.border_focus)
            .text_color(p.text_primary)
    } else {
        el.bg(p.input)
            .border_color(p.border_subtle)
            .text_color(p.text_secondary)
            .hover(|s| s.bg(p.hover).text_color(p.text_primary))
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "image viewer unit tests assert header dimension parsing"
    )]

    use super::*;

    #[test]
    fn recognizes_common_image_extensions_case_insensitively() {
        assert!(is_image_preview_path(Path::new("shot.png")));
        assert!(is_image_preview_path(Path::new("PHOTO.JPG")));
        assert!(is_image_preview_path(Path::new("banner.jpeg")));
        assert!(is_image_preview_path(Path::new("icon.webp")));
        assert!(is_image_preview_path(Path::new("anim.gif")));
        assert!(is_image_preview_path(Path::new("logo.svg")));
        assert!(!is_image_preview_path(Path::new("Main.java")));
        assert!(!is_image_preview_path(Path::new("README.md")));
    }

    #[test]
    fn probes_png_and_jpeg_dimensions_from_headers() {
        let dir = std::env::temp_dir().join(format!("kova-img-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        // Minimal valid PNG header (24 bytes): 800x600.
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&800u32.to_be_bytes());
        png.extend_from_slice(&600u32.to_be_bytes());
        let png_path = dir.join("test.png");
        std::fs::write(&png_path, png).expect("write png");
        assert_eq!(probe_image_dimensions(&png_path), Some((800, 600)));

        // Minimal valid JPEG SOI + SOF0 header: 1280x720.
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xC0];
        jpg.extend_from_slice(&11u16.to_be_bytes()); // segment len
        jpg.push(8); // precision
        jpg.extend_from_slice(&720u16.to_be_bytes()); // height
        jpg.extend_from_slice(&1280u16.to_be_bytes()); // width
        jpg.extend_from_slice(&[3, 1, 0x11, 0]);
        let jpg_path = dir.join("test.jpg");
        std::fs::write(&jpg_path, jpg).expect("write jpg");
        assert_eq!(probe_image_dimensions(&jpg_path), Some((1280, 720)));

        drop(std::fs::remove_dir_all(&dir));
    }
}
