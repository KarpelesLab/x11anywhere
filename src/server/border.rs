//! Window border and background attributes
//!
//! A window border is either a pixel or a tile copied from a pixmap
//! (CWBorderPixmap). The default for a new window, and the explicit
//! CopyFromParent border-pixmap value, copy the parent's border: its pixel
//! or its tile (later changes of the parent do not affect the child). The
//! root window's border is black.
//!
//! A window background is None (the default), ParentRelative, a pixel or a
//! tile copied from a pixmap (CWBackPixel / CWBackPixmap); the backend
//! paints ClearArea and exposed areas with it.
//!
//! Pixmap-valued attributes are validated before anything changes:
//! BadPixmap for an unknown pixmap, BadMatch for a pixmap (or
//! ParentRelative / CopyFromParent parent) of another depth than the
//! window, and for border or background attributes on an InputOnly window.

use super::dispatch::{error_code, WindowAttributes};
use super::Server;
use crate::backend::WindowBackground;
use crate::protocol::{Window, WindowClass};
use std::error::Error;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Pixmap error code
const BAD_PIXMAP: u8 = 4;

/// background-pixmap None
const BACKGROUND_NONE: u32 = 0;
/// background-pixmap ParentRelative
const PARENT_RELATIVE: u32 = 1;
/// border-pixmap CopyFromParent
const COPY_FROM_PARENT: u32 = 0;

/// An X error for a request: (error code, bad value)
pub type AttributeError = (u8, u32);

impl Server {
    /// Depth of a window: 0 for InputOnly windows, the root depth otherwise
    fn window_depth(&self, window: Window) -> u8 {
        if window == self.root_window {
            return 24;
        }
        match self.window_info.get(&window) {
            Some(info) if info.class == WindowClass::InputOnly => 0,
            _ => 24,
        }
    }

    /// Validate the border and background attributes of a CreateWindow
    /// (`class` already resolved from CopyFromParent)
    pub fn check_new_window_attributes(
        &self,
        parent: Window,
        class: WindowClass,
        attrs: &WindowAttributes,
    ) -> std::result::Result<(), AttributeError> {
        let class = match class {
            WindowClass::CopyFromParent => self
                .window_info
                .get(&parent)
                .map(|i| i.class)
                .unwrap_or(WindowClass::InputOutput),
            other => other,
        };
        let depth = if class == WindowClass::InputOnly {
            0
        } else {
            24
        };
        self.check_pixmap_attributes(depth, self.window_depth(parent), attrs)
    }

    /// Validate the border and background attributes of a
    /// ChangeWindowAttributes
    pub fn check_window_attribute_change(
        &self,
        window: Window,
        attrs: &WindowAttributes,
    ) -> std::result::Result<(), AttributeError> {
        let parent_depth = match self.window_info.get(&window) {
            Some(info) => self.window_depth(info.parent),
            None => 24,
        };
        self.check_pixmap_attributes(self.window_depth(window), parent_depth, attrs)
    }

    fn check_pixmap_attributes(
        &self,
        depth: u8,
        parent_depth: u8,
        attrs: &WindowAttributes,
    ) -> std::result::Result<(), AttributeError> {
        if depth == 0 {
            // InputOnly windows have neither border nor background
            let bad = attrs.background_pixmap.is_some()
                || attrs.background_pixel.is_some()
                || attrs.border_pixmap.is_some()
                || attrs.border_pixel.is_some();
            return if bad {
                Err((error_code::BAD_MATCH, 0))
            } else {
                Ok(())
            };
        }
        let pixmap_depth = |id: u32| match self.get_pixmap_info(id) {
            Some(info) if info.depth == depth => Ok(()),
            Some(_) => Err((error_code::BAD_MATCH, id)),
            None => Err((BAD_PIXMAP, id)),
        };
        match attrs.background_pixmap {
            None | Some(BACKGROUND_NONE) => {}
            Some(PARENT_RELATIVE) if parent_depth == depth => {}
            Some(PARENT_RELATIVE) => return Err((error_code::BAD_MATCH, PARENT_RELATIVE)),
            Some(id) => pixmap_depth(id)?,
        }
        match attrs.border_pixmap {
            None => {}
            Some(COPY_FROM_PARENT) if parent_depth == depth => {}
            Some(COPY_FROM_PARENT) => return Err((error_code::BAD_MATCH, 0)),
            Some(id) => pixmap_depth(id)?,
        }
        Ok(())
    }

    /// Pass the background attributes of CreateWindow /
    /// ChangeWindowAttributes to the backend (a background pixel overrides
    /// a background pixmap given in the same request)
    pub(crate) fn apply_window_background(
        &mut self,
        window: Window,
        attrs: &WindowAttributes,
    ) -> Result<()> {
        let background = match (attrs.background_pixel, attrs.background_pixmap) {
            (Some(pixel), _) => WindowBackground::Pixel(pixel),
            (None, Some(BACKGROUND_NONE)) => WindowBackground::None,
            (None, Some(PARENT_RELATIVE)) => WindowBackground::ParentRelative,
            (None, Some(id)) => match self.backend_pixmap(id) {
                Some(p) => WindowBackground::Pixmap(p),
                None => {
                    log::warn!(
                        "Background pixmap 0x{:x} of window 0x{:x} does not exist",
                        id,
                        window.id().get()
                    );
                    return Ok(());
                }
            },
            (None, None) => return Ok(()),
        };
        if let Some(info) = self.window_info.get_mut(&window) {
            info.background = background_attribute(attrs);
        }
        if window == self.root_window {
            // Painted into the server-side root contents (see root.rs)
            self.set_root_background(attrs.background_pixel, attrs.background_pixmap);
            return Ok(());
        }
        let Some(&backend_window) = self.windows.get(&window) else {
            return Ok(());
        };
        self.backend
            .set_window_background(backend_window, background)
    }

    /// Border pixel passed to the backend for a new window: the explicit
    /// border pixel, or the parent's border pixel when the border is
    /// copied from the parent (None for pixmap borders)
    pub(crate) fn initial_border_pixel(
        &self,
        parent: Window,
        attrs: &WindowAttributes,
    ) -> Option<u32> {
        if attrs.border_pixel.is_some() {
            return attrs.border_pixel;
        }
        if attrs.border_pixmap.is_some_and(|p| p != 0) {
            return None;
        }
        match self.window_info.get(&parent) {
            Some(info) if info.border_pixmap.is_some() => None,
            Some(info) => info.border_pixel,
            None => None,
        }
    }

    /// New window without any border attribute: copy the parent's border
    /// tile (the parent's border pixel was passed at creation)
    pub(crate) fn inherit_border_pixmap(
        &mut self,
        window: Window,
        attrs: &WindowAttributes,
    ) -> Result<()> {
        if attrs.border_pixel.is_some() || attrs.border_pixmap.is_some() {
            return Ok(());
        }
        let parent = match self.window_info.get(&window) {
            Some(info) => info.parent,
            None => return Ok(()),
        };
        if self
            .window_info
            .get(&parent)
            .is_some_and(|p| p.border_pixmap.is_some())
        {
            self.set_border_pixmap(window, 0)?;
        }
        Ok(())
    }

    /// Set the border-pixmap attribute (`pixmap` 0 = CopyFromParent)
    pub(crate) fn set_border_pixmap(&mut self, window: Window, pixmap: u32) -> Result<()> {
        let Some(&backend_window) = self.windows.get(&window) else {
            return Ok(());
        };
        let Some(info) = self.window_info.get(&window) else {
            return Ok(());
        };
        let (parent, width) = (info.parent, info.border_width);
        if pixmap == 0 {
            let (parent_pixmap, parent_pixel) = self
                .window_info
                .get(&parent)
                .map_or((None, None), |p| (p.border_pixmap, p.border_pixel));
            let parent_backend = self.windows.get(&parent).copied();
            if let (Some(source), Some(parent_backend)) = (parent_pixmap, parent_backend) {
                if let Some(info) = self.window_info.get_mut(&window) {
                    info.border_pixmap = Some(source);
                    info.border_pixel = None;
                }
                return self
                    .backend
                    .copy_window_border_pixmap(backend_window, parent_backend);
            }
            // Pixel border of the parent (the root's border is black)
            let pixel = parent_pixel.unwrap_or(0);
            if let Some(info) = self.window_info.get_mut(&window) {
                info.border_pixmap = None;
                info.border_pixel = Some(pixel);
            }
            return self
                .backend
                .set_window_border(backend_window, width, Some(pixel));
        }
        let Some(backend_pixmap) = self.backend_pixmap(pixmap) else {
            log::warn!(
                "Border pixmap 0x{:x} of window 0x{:x} does not exist",
                pixmap,
                window.id().get()
            );
            return Ok(());
        };
        if let Some(info) = self.window_info.get_mut(&window) {
            info.border_pixmap = Some(pixmap);
            info.border_pixel = None;
        }
        self.backend
            .set_window_border_pixmap(backend_window, backend_pixmap)
    }
}

/// Background attribute of a window, as the client set it
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackgroundAttr {
    #[default]
    None,
    ParentRelative,
    Pixel(u32),
    /// The pixmap the background tile was copied from
    Pixmap(u32),
}

/// The background attribute set by a CreateWindow /
/// ChangeWindowAttributes value list (the pixel overrides the pixmap)
fn background_attribute(attrs: &WindowAttributes) -> BackgroundAttr {
    match (attrs.background_pixel, attrs.background_pixmap) {
        (Some(pixel), _) => BackgroundAttr::Pixel(pixel),
        (None, Some(BACKGROUND_NONE)) | (None, None) => BackgroundAttr::None,
        (None, Some(PARENT_RELATIVE)) => BackgroundAttr::ParentRelative,
        (None, Some(id)) => BackgroundAttr::Pixmap(id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::null::NullBackend;
    use crate::protocol::{VisualID, WindowClass};
    use std::sync::{Arc, Mutex};

    fn server() -> (Server, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let backend = NullBackend::new().with_log(log.clone());
        let mut s = Server::new(Box::new(backend)).unwrap();
        assert_eq!(s.register_client(), 1);
        (s, log)
    }

    fn create(s: &mut Server, id: u32, parent: Window, attrs: &WindowAttributes) {
        s.create_window(
            1,
            Window::new(id),
            parent,
            0,
            0,
            10,
            10,
            2,
            WindowClass::InputOutput,
            VisualID::new(0x21),
            attrs,
        )
        .unwrap();
    }

    fn take(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        std::mem::take(&mut *log.lock().unwrap())
            .into_iter()
            .filter(|l| l.starts_with("border"))
            .collect()
    }

    #[test]
    fn border_pixmap_and_copy_from_parent() {
        let (mut s, log) = server();
        let root = s.root_window();
        s.create_pixmap(0x50, 4, 4, 24).unwrap();
        let bp = s.backend_pixmap(0x50).unwrap();
        create(
            &mut s,
            0x10,
            root,
            &WindowAttributes {
                border_pixel: Some(0xff0000),
                ..Default::default()
            },
        );
        // Child without border attributes copies the parent's pixel
        create(
            &mut s,
            0x11,
            Window::new(0x10),
            &WindowAttributes::default(),
        );
        assert_eq!(
            s.window_info[&Window::new(0x11)].border_pixel,
            Some(0xff0000)
        );
        take(&log);

        {
            // Pixmap border on the parent
            let attrs = WindowAttributes::parse(1 << 2, &0x50u32.to_le_bytes());
            s.apply_window_attributes(Window::new(0x10), 1, &attrs)
                .unwrap();
            assert_eq!(s.window_info[&Window::new(0x10)].border_pixmap, Some(0x50));
            assert_eq!(s.window_info[&Window::new(0x10)].border_pixel, None);
            let calls = take(&log);
            assert_eq!(calls.len(), 1);
            assert!(calls[0].starts_with("border_pixmap"), "{:?}", calls);
            assert!(calls[0].ends_with(&format!(" {}", bp)), "{:?}", calls);

            // New child copies the tile
            create(
                &mut s,
                0x12,
                Window::new(0x10),
                &WindowAttributes::default(),
            );
            assert_eq!(s.window_info[&Window::new(0x12)].border_pixmap, Some(0x50));
            let calls = take(&log);
            assert!(
                calls.iter().any(|c| c.starts_with("border_copy")),
                "{:?}",
                calls
            );

            // Explicit CopyFromParent on the earlier child
            let attrs = WindowAttributes::parse(1 << 2, &0u32.to_le_bytes());
            s.apply_window_attributes(Window::new(0x11), 1, &attrs)
                .unwrap();
            assert_eq!(s.window_info[&Window::new(0x11)].border_pixmap, Some(0x50));

            // A border pixel replaces the pixmap
            let attrs = WindowAttributes::parse(1 << 3, &0x00ff00u32.to_le_bytes());
            s.apply_window_attributes(Window::new(0x10), 1, &attrs)
                .unwrap();
            assert_eq!(s.window_info[&Window::new(0x10)].border_pixmap, None);
            assert_eq!(
                s.window_info[&Window::new(0x10)].border_pixel,
                Some(0x00ff00)
            );
        }

        // Pixel and pixmap together: the pixel wins
        let mut values = 0x50u32.to_le_bytes().to_vec();
        values.extend_from_slice(&0x0000ffu32.to_le_bytes());
        let attrs = WindowAttributes::parse((1 << 2) | (1 << 3), &values);
        create(&mut s, 0x13, root, &attrs);
        assert_eq!(s.window_info[&Window::new(0x13)].border_pixel, Some(0xff));
        assert_eq!(s.window_info[&Window::new(0x13)].border_pixmap, None);

        // Top-level CopyFromParent: the root border is black
        let attrs = WindowAttributes::parse(1 << 2, &0u32.to_le_bytes());
        s.apply_window_attributes(Window::new(0x13), 1, &attrs)
            .unwrap();
        assert_eq!(s.window_info[&Window::new(0x13)].border_pixel, Some(0));
    }

    fn take_prefixed(log: &Arc<Mutex<Vec<String>>>, prefix: &str) -> Vec<String> {
        std::mem::take(&mut *log.lock().unwrap())
            .into_iter()
            .filter(|l| l.starts_with(prefix))
            .collect()
    }

    #[test]
    fn background_attributes_reach_the_backend() {
        let (mut s, log) = server();
        let root = s.root_window();
        s.create_pixmap(0x50, 4, 4, 24).unwrap();
        let bp = s.backend_pixmap(0x50).unwrap();
        create(&mut s, 0x10, root, &WindowAttributes::default());
        let bw = s.windows[&Window::new(0x10)].0;
        assert!(take_prefixed(&log, "background").is_empty());
        assert_eq!(
            s.window_info[&Window::new(0x10)].background,
            BackgroundAttr::None
        );

        let cases: [(u32, Vec<u32>, String, BackgroundAttr); 4] = [
            (
                1 << 1,
                vec![0x123456],
                "Pixel(1193046)".into(),
                BackgroundAttr::Pixel(0x123456),
            ),
            (
                1,
                vec![0x50],
                format!("Pixmap({})", bp),
                BackgroundAttr::Pixmap(0x50),
            ),
            (
                1,
                vec![1],
                "ParentRelative".into(),
                BackgroundAttr::ParentRelative,
            ),
            (1, vec![0], "None".into(), BackgroundAttr::None),
        ];
        for (mask, values, expected, attr) in cases {
            let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
            let attrs = WindowAttributes::parse(mask, &bytes);
            assert_eq!(
                s.check_window_attribute_change(Window::new(0x10), &attrs),
                Ok(())
            );
            s.apply_window_attributes(Window::new(0x10), 1, &attrs)
                .unwrap();
            assert_eq!(
                take_prefixed(&log, "background"),
                vec![format!("background {} {}", bw, expected)]
            );
            assert_eq!(s.window_info[&Window::new(0x10)].background, attr);
        }

        // Pixel and pixmap together: the pixel wins
        let mut values = 0x50u32.to_le_bytes().to_vec();
        values.extend_from_slice(&0xffu32.to_le_bytes());
        let attrs = WindowAttributes::parse(0b11, &values);
        s.apply_window_attributes(Window::new(0x10), 1, &attrs)
            .unwrap();
        assert_eq!(
            take_prefixed(&log, "background"),
            vec![format!("background {} Pixel(255)", bw)]
        );

        // CreateWindow with a background pixmap
        let attrs = WindowAttributes::parse(1, &0x50u32.to_le_bytes());
        create(&mut s, 0x11, root, &attrs);
        let bw11 = s.windows[&Window::new(0x11)].0;
        assert_eq!(
            take_prefixed(&log, "background"),
            vec![format!("background {} Pixmap({})", bw11, bp)]
        );
    }

    #[test]
    fn invalid_pixmap_attributes_are_errors() {
        let (mut s, _log) = server();
        let root = s.root_window();
        s.create_pixmap(0x50, 4, 4, 24).unwrap();
        s.create_pixmap(0x51, 4, 4, 1).unwrap();
        create(&mut s, 0x10, root, &WindowAttributes::default());
        let w = Window::new(0x10);
        let check = |s: &Server, mask: u32, value: u32| {
            let attrs = WindowAttributes::parse(mask, &value.to_le_bytes());
            s.check_window_attribute_change(w, &attrs)
        };
        // Background pixmap: unknown, wrong depth, valid, None, ParentRelative
        assert_eq!(check(&s, 1, 0x99), Err((BAD_PIXMAP, 0x99)));
        assert_eq!(check(&s, 1, 0x51), Err((error_code::BAD_MATCH, 0x51)));
        assert_eq!(check(&s, 1, 0x50), Ok(()));
        assert_eq!(check(&s, 1, 0), Ok(()));
        assert_eq!(check(&s, 1, 1), Ok(()));
        // Border pixmap: unknown, wrong depth, valid, CopyFromParent
        assert_eq!(check(&s, 1 << 2, 0x99), Err((BAD_PIXMAP, 0x99)));
        assert_eq!(check(&s, 1 << 2, 0x51), Err((error_code::BAD_MATCH, 0x51)));
        assert_eq!(check(&s, 1 << 2, 0x50), Ok(()));
        assert_eq!(check(&s, 1 << 2, 0), Ok(()));
        // A window id is not a pixmap
        assert_eq!(check(&s, 1, 0x10), Err((BAD_PIXMAP, 0x10)));

        // CreateWindow: same checks, and none of these on InputOnly
        let attrs = WindowAttributes::parse(1, &0x99u32.to_le_bytes());
        assert_eq!(
            s.check_new_window_attributes(root, WindowClass::InputOutput, &attrs),
            Err((BAD_PIXMAP, 0x99))
        );
        let attrs = WindowAttributes::parse(1 << 1, &0u32.to_le_bytes());
        assert_eq!(
            s.check_new_window_attributes(root, WindowClass::InputOutput, &attrs),
            Ok(())
        );
        assert_eq!(
            s.check_new_window_attributes(root, WindowClass::InputOnly, &attrs),
            Err((error_code::BAD_MATCH, 0))
        );
        let ok = WindowAttributes::parse(1 << 11, &0u32.to_le_bytes());
        assert_eq!(
            s.check_new_window_attributes(root, WindowClass::InputOnly, &ok),
            Ok(())
        );
    }

    #[test]
    fn clear_area_extends_clips_and_exposes() {
        let (mut s, log) = server();
        let root = s.root_window();
        let w = Window::new(0x10);
        create(&mut s, 0x10, root, &WindowAttributes::default());
        let bw = s.windows[&w].0;
        s.set_client_event_mask(w, 1, crate::server::dispatch::event_mask::EXPOSURE);
        s.map_window(w, 1).unwrap();
        s.take_client_events(1);
        take_prefixed(&log, "clear");

        // Zero width: to the right edge from x; height clipped to the window
        s.clear_area(w, 3, 2, 0, 50, true).unwrap();
        assert_eq!(
            take_prefixed(&log, "clear"),
            vec![format!("clear {} 3 2 7 8", bw)]
        );
        let events = s.take_client_events(1);
        assert_eq!(events.len(), 1);
        let e = &events[0];
        assert_eq!(e[0], 12); // Expose
        assert_eq!(u16::from_le_bytes([e[8], e[9]]), 3);
        assert_eq!(u16::from_le_bytes([e[10], e[11]]), 2);
        assert_eq!(u16::from_le_bytes([e[12], e[13]]), 7);
        assert_eq!(u16::from_le_bytes([e[14], e[15]]), 8);

        // No exposures requested; an area outside the window does nothing
        s.clear_area(w, 0, 0, 0, 0, false).unwrap();
        assert_eq!(
            take_prefixed(&log, "clear"),
            vec![format!("clear {} 0 0 10 10", bw)]
        );
        assert!(s.take_client_events(1).is_empty());
        s.clear_area(w, 20, 0, 5, 5, true).unwrap();
        assert!(take_prefixed(&log, "clear").is_empty());
        assert!(s.take_client_events(1).is_empty());
    }
}
