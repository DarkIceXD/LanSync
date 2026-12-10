//! A resolution-independent illustration of a folder shared by two devices.
use nsh_core::{
    canvas::{LineCap, LineJoin},
    color::rgb,
    prelude::*,
};

pub(crate) fn devices() -> impl IntoElement {
    let line = rgb(0x548673);
    let mint = rgb(0xc9eab7);
    let ink = rgb(0x183f34);
    let drawing = Painter::new()
        .line_join(LineJoin::Round)
        .line_cap(LineCap::Round);

    // The orbital paths sit behind the devices and connect their silhouettes.
    let mut drawing = drawing
        .save()
        .translate(140.0, 94.0)
        .rotate(-0.2)
        .scale(1.0, 0.43)
        .stroke_style(rgb(0x386352))
        .line_width(1.2);
    for radius in [83.0, 110.0, 136.0] {
        drawing = drawing
            .begin_path()
            .arc(0.0, 0.0, radius, 0.0, std::f32::consts::TAU)
            .stroke();
    }
    let drawing = drawing
        .restore()
        .stroke_style(line)
        .line_width(1.6)
        .line_dash(&[px(3.0), px(5.0)])
        .stroke_svg(
            "M111 67 L147 46 Q151 43 156 46 L194 69 M90 130 L117 145 Q121 147 125 145 L208 99",
        )
        .line_dash(&[])
        .fill_color(mint)
        .begin_path()
        .arc(151.0, 44.8, 2.6, 0.0, std::f32::consts::TAU)
        .fill()
        .begin_path()
        .arc(164.0, 123.0, 2.4, 0.0, std::f32::consts::TAU)
        .fill();

    // Laptop lid, display and keyboard share the same perspective.
    let drawing = drawing
        .save()
        .transform([1.0, -0.23, 0.0, 1.0, 37.0, 50.0])
        .fill_color(rgb(0x5e8974))
        .fill_svg("M0 5 Q0 0 5 0 H102 Q107 0 107 5 V69 H0 Z")
        .fill_color(rgb(0x224b3d))
        .fill_svg("M3 8 Q3 3 8 3 H103 Q108 3 108 8 V72 H3 Z")
        .stroke_style(rgb(0x94b79d))
        .line_width(1.1)
        .stroke_svg("M3 72 V8 Q3 3 8 3 H103 Q108 3 108 8 V72")
        .fill_color(rgb(0x335e49))
        .fill_svg("M9 10 H101 V64 H9 Z")
        .fill_color(rgb(0x8db696))
        .fill_svg("M36 28 Q36 25 39 25 H49 L53 30 H72 Q75 30 75 33 V50 H36 Z")
        .fill_color(mint)
        .fill_svg("M37 34 H78 Q80 34 79 37 L75 52 Q75 54 72 54 H37 Q34 54 35 51 L37 34 Z")
        .restore()
        .fill_color(rgb(0x4e7964))
        .fill_svg("M40 122 L145 98 L172 112 V117 L69 142 Q66 143 63 141 L40 127 Z")
        .fill_color(rgb(0xabc8ac))
        .fill_svg("M40 122 L145 97 L172 112 L66 138 Z")
        .fill_color(rgb(0x638d76))
        .fill_svg("M52 121 L141 100 L156 108 L67 129 Z")
        .stroke_style(rgb(0x98b69b))
        .line_width(0.85)
        .stroke_svg(
            "M59 122 L143 102 M64 125 L148 105 M79 117 L90 123 M99 112 L110 118 M119 107 L130 113",
        )
        .fill_color(rgb(0x829f87))
        .fill_svg("M98 127 L120 122 L126 125 L104 130 Z");

    // Phone with the two arrows from the LANSync mark.
    let phone = "M6 0 H34 Q40 0 40 6 V65 Q40 71 34 71 H6 Q0 71 0 65 V6 Q0 0 6 0 Z";
    let drawing = drawing
        .save()
        .transform([1.0, -0.23, 0.0, 1.0, 192.0, 69.0])
        .fill_color(rgb(0x82a98d))
        .fill_svg(phone)
        .translate(3.3, 2.3)
        .fill_color(ink)
        .fill_svg(phone)
        .stroke_style(rgb(0xaccdb0))
        .line_width(1.1)
        .stroke_svg(phone)
        .fill_color(rgb(0x39634d))
        .fill_svg("M4 10 H36 V60 H4 Z")
        .stroke_style(mint)
        .line_width(2.2)
        .stroke_svg("M10 32 L14 28 H28 M24 24 L28 28 L24 32 M31 39 L27 43 H13 M17 39 L13 43 L17 47")
        .stroke_style(line)
        .line_width(2.0)
        .stroke_svg("M16 5 H24 M16 65 H24")
        .restore();
    canvas(drawing)
        .w(px(280.0))
        .h(px(174.0))
        .flex_shrink_0()
        .accessible(false)
}
