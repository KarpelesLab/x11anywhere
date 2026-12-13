//! Window border attributes: border-pixmap and CopyFromParent semantics
//!
//! A window border is either a pixel or a tile copied from a pixmap
//! (CWBorderPixmap). The default for a new window, and the explicit
//! CopyFromParent border-pixmap value, copy the parent's border: its pixel
//! or its tile (later changes of the parent do not affect the child). The
//! root window's border is black.

use super::dispatch::WindowAttributes;
use super::Server;
use crate::protocol::Window;
use std::error::Error;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

impl Server {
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
}
