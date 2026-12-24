//! Colours, fonts and the few shapes the pages are built from.

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, RichText, Stroke, Theme, Ui};
use std::sync::Arc;

pub const GOOD: Color32 = Color32::from_rgb(46, 160, 87);
pub const WARN: Color32 = Color32::from_rgb(214, 130, 20);
const BRAND: Color32 = Color32::from_rgb(18, 104, 132);

fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub fn apply(ctx: &egui::Context) {
    // Follows the system's light or dark setting.
    for theme in [Theme::Dark, Theme::Light] {
        let dark = theme == Theme::Dark;
        let pick = |d, l| rgb(if dark { d } else { l });
        let mut v = theme.default_visuals();
        v.panel_fill = pick(0x15181c, 0xf4f6f7);
        v.window_fill = pick(0x1e2329, 0xffffff);
        v.faint_bg_color = pick(0x1e2329, 0xffffff);
        v.extreme_bg_color = pick(0x0f1215, 0xffffff);
        v.window_stroke = Stroke::new(1.0, pick(0x323a42, 0xd3dade));
        v.selection.bg_fill = BRAND;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.weak_text_color = Some(pick(0x98a3ad, 0x5a6670));
        v.widgets.noninteractive.fg_stroke.color = pick(0xd5dbe0, 0x2a3138);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, pick(0x2a3138, 0xdde3e6));
        for (w, fill) in [
            (&mut v.widgets.inactive, pick(0x2b323a, 0xe6ebee)),
            (&mut v.widgets.hovered, pick(0x37404a, 0xd9e0e4)),
            (&mut v.widgets.active, pick(0x424d58, 0xcbd4d9)),
            (&mut v.widgets.open, pick(0x2b323a, 0xe6ebee)),
        ] {
            w.weak_bg_fill = fill;
            w.bg_fill = fill;
            w.fg_stroke.color = pick(0xeef1f3, 0x1b2126);
            w.bg_stroke = Stroke::NONE;
            w.corner_radius = CornerRadius::same(7);
            w.expansion = 0.0;
        }
        ctx.style_mut_of(theme, |s| {
            s.visuals = v;
            // Animations cost processor time and add nothing here.
            s.animation_time = 0.0;
            s.spacing.item_spacing = egui::vec2(8.0, 7.0);
            s.spacing.button_padding = egui::vec2(13.0, 7.0);
            for (style, font) in s.text_styles.iter_mut() {
                font.size = match style {
                    egui::TextStyle::Heading => 23.0,
                    egui::TextStyle::Small => 12.0,
                    _ => 14.5,
                };
            }
        });
    }
    fonts(ctx, Asian::default());
}

/// Which large fonts the chat titles call for.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Asian {
    /// Chinese characters and Japanese.
    han: bool,
    korean: bool,
}

impl Asian {
    pub fn needed<'a>(texts: impl Iterator<Item = &'a str>) -> Self {
        let mut out = Asian::default();
        for c in texts.flat_map(str::chars).map(|c| c as u32).filter(|c| *c >= 0x1100) {
            out.han |= matches!(c, 0x2e80..=0x312f | 0x3190..=0x9fff | 0xf900..=0xfaff | 0xff00..=0xffef);
            out.korean |= matches!(c, 0x1100..=0x11ff | 0x3130..=0x318f | 0xac00..=0xd7af);
        }
        out
    }
}

/// Maps the first of these files that exists, so only the parts of a font that are drawn take up memory.
fn open_font(files: &[&str]) -> Option<FontData> {
    files.iter().find_map(|f| {
        let file = std::fs::File::open(f).ok()?;
        // SAFETY: system fonts are not rewritten in place while programs run.
        let map = unsafe { memmap2::Mmap::map(&file) }.ok()?;
        // Fonts change at most once after the start, so keeping them for good leaks nothing that matters.
        Some(FontData::from_static(Box::leak(Box::new(map))))
    })
}

/// The system's own font when it is where it belongs; egui's built-in one otherwise.
pub fn fonts(ctx: &egui::Context, asian: Asian) {
    let (text, han, korean): (&[&str], &[&str], &[&str]) = if cfg!(windows) {
        (&[r"C:\Windows\Fonts\segoeui.ttf"], &[r"C:\Windows\Fonts\msyh.ttc", r"C:\Windows\Fonts\YuGothM.ttc"], &[r"C:\Windows\Fonts\malgun.ttf"])
    } else if cfg!(target_os = "macos") {
        (
            &["/System/Library/Fonts/SFNS.ttf", "/System/Library/Fonts/Helvetica.ttc"],
            &["/System/Library/Fonts/Hiragino Sans GB.ttc", "/System/Library/Fonts/PingFang.ttc", "/System/Library/Fonts/STHeiti Light.ttc"],
            &["/System/Library/Fonts/AppleSDGothicNeo.ttc"],
        )
    } else {
        // One Noto file covers all three languages.
        const CJK: &[&str] = &["/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc", "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc"];
        (
            &["/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf", "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf", "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", "/usr/share/fonts/TTF/DejaVuSans.ttf", "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf"],
            CJK,
            CJK,
        )
    };
    let mut defs = FontDefinitions::default();
    for (name, wanted, files, first) in [("system", true, text, true), ("han", asian.han, han, false), ("korean", asian.korean, korean, false)] {
        if let Some(font) = wanted.then(|| open_font(files)).flatten() {
            defs.font_data.insert(name.into(), Arc::new(font));
            let list = defs.families.entry(FontFamily::Proportional).or_default();
            list.insert(if first { 0 } else { list.len() }, name.into());
        }
    }
    ctx.set_fonts(defs);
}

fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(11.0, 11.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 5.0, color);
}

fn panel(ui: &Ui) -> egui::Frame {
    let v = ui.visuals();
    egui::Frame::new().fill(v.faint_bg_color).stroke(v.widgets.noninteractive.bg_stroke).corner_radius(10).inner_margin(16)
}

/// A titled box; the coloured edge marks a problem.
pub fn card(ui: &mut Ui, color: Color32, title: &str, body: impl FnOnce(&mut Ui)) {
    let shown = panel(ui).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.add(egui::Label::new(RichText::new(title).size(16.0).strong()).wrap());
        body(ui);
    });
    if color == WARN {
        let mut edge = shown.response.rect.shrink2(egui::vec2(0.0, 10.0));
        edge.set_width(4.0);
        ui.painter().rect_filled(edge, 2, color);
    }
    ui.add_space(6.0);
}

/// Several one-line facts in one box: name, state, and an optional button.
pub fn rows(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    panel(ui).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui);
    });
    ui.add_space(6.0);
}

pub fn row(ui: &mut Ui, color: Color32, name: &str, state: &str, end: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.set_min_height(32.0);
        dot(ui, color);
        ui.allocate_ui_with_layout(egui::vec2(110.0, 20.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_min_width(110.0);
            ui.label(RichText::new(name).strong());
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            end(ui);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(state).weak()).truncate());
            });
        });
    });
}

pub fn bullet(ui: &mut Ui, color: Color32, text: &str) {
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.add_space(5.0);
            dot(ui, color);
        });
        ui.add(egui::Label::new(text).wrap());
    });
}

pub fn dialog(ctx: &egui::Context, id: egui::Id, width: f32, body: impl FnOnce(&mut Ui)) -> egui::ModalResponse<()> {
    let frame = egui::Frame::popup(&ctx.global_style()).inner_margin(22).corner_radius(12);
    egui::Modal::new(id).frame(frame).show(ctx, |ui| {
        ui.set_width(width);
        body(ui);
    })
}

/// The main button of a box. The label says exactly what happens.
pub fn main_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE).strong()).fill(BRAND)
}

#[cfg(test)]
mod tests {
    use super::Asian;

    #[test]
    fn large_fonts_load_only_for_titles_that_need_them() {
        let need = |t: &str| Asian::needed([t].into_iter());
        assert_eq!(need("Fix the café schema, 100% – ok 🎉"), Asian::default());
        assert_eq!(need("修复 bug"), Asian { han: true, korean: false });
        assert_eq!(need("テスト"), Asian { han: true, korean: false });
        assert_eq!(need("안녕"), Asian { han: false, korean: true });
    }
}
