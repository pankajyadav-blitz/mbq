use super::canvas::Canvas;
use std::io;

pub struct Screen {
    pub cell_size: (usize, usize),
    pub has_sixel: bool,
    pub has_true_colour: bool,
}

pub fn are_animations_allowed(_opt_out_variable: &str) -> bool {
    false
}

pub fn image_cell_size() -> Option<(usize, usize)> {
    None
}

pub fn defer_interrupts(_deferred: bool) {}

impl Screen {
    pub fn open() -> Option<Screen> {
        None
    }

    pub fn is_held(&self) -> bool {
        false
    }

    pub fn size(&self) -> (usize, usize) {
        (0, 0)
    }

    pub fn canvas(&self, columns: usize, rows: usize) -> Canvas {
        Canvas::new(columns, rows, 1.0)
    }

    pub fn write(&mut self, _text: &str) -> io::Result<()> {
        Ok(())
    }
}
