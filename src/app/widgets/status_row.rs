//! Compact reusable shell status row.

use core::convert::Infallible;

use embedded_graphics::{
    pixelcolor::BinaryColor,
    prelude::{Drawable, Point, Primitive, Size},
    primitives::{PrimitiveStyle, Rectangle},
};

use crate::{
    app::{
        display::DisplayPreferences,
        typography::{Text, UiTextRole},
    },
    orientation::OrientedFrameBuffer,
};

/// Product status labels rendered directly below the header.
pub struct StatusRow<'a> {
    pub left: &'a str,
    pub middle: &'a str,
    pub right: &'a str,
}

/// Draw a three-part status strip.
pub fn draw_status_row(
    display: &mut OrientedFrameBuffer<'_>,
    preferences: DisplayPreferences,
    status: StatusRow<'_>,
) -> Result<(), Infallible> {
    let outline = PrimitiveStyle::with_stroke(BinaryColor::On, 1);

    Rectangle::new(Point::new(14, 80), Size::new(452, 42))
        .into_styled(outline)
        .draw(display)?;
    for (text, left, width) in [
        (status.left, 24, 144),
        (status.middle, 176, 174),
        (status.right, 358, 102),
    ] {
        let style = preferences.fitted_style(UiTextRole::Body, BinaryColor::On, text, width);
        Text::new(text, Point::new(left, 108), style).draw(display)?;
    }
    Ok(())
}
