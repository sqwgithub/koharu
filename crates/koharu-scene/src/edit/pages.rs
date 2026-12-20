//! Page ops.

use super::Run;
use crate::{Background, Created, Error, Hash, Page, PageId, Rect, Ref, Result, Size};

impl Run<'_, '_> {
    pub(super) fn resize_dialogue(&mut self, index: usize) -> Result<()> {
        let mut changes = Vec::new();
        for page in self.project.pages().filter(|p| !p.excluded) {
            let Some(widths) = page.dialogue_ink_widths() else {
                continue;
            };
            for layer in crate::project::depth_first(&page.layers) {
                let crate::Content::Block(block) = &layer.content else {
                    continue;
                };
                let Some(text) = &block.translation else {
                    continue;
                };
                // Older generated translations stored the lower median as an
                // explicit size. Retain other sizes, marked text and custom fits.
                if text.style.chars.size != Some(widths.0)
                    || text.direction != crate::Direction::Vertical
                    || !matches!(
                        text.frame,
                        crate::Frame::Box {
                            fit: crate::Fit::Best,
                            ..
                        } | crate::Frame::Path {
                            fit: crate::PathFit::Best,
                            ..
                        }
                    )
                    || text
                        .content
                        .0
                        .iter()
                        .any(|span| span.attributes.size.is_some())
                    || !layer
                        .attributes
                        .get("c2pa")
                        .is_some_and(|data| data.contains_key("translation"))
                    || self.project.locked_at(layer.id).is_some()
                {
                    continue;
                }
                let size = block.translation_size(&text.language, Some(widths));
                if size != text.style.chars.size {
                    changes.push((layer.id, size));
                }
            }
        }
        for (layer, size) in changes {
            self.update_layer(
                index,
                &layer.into(),
                &serde_json::json!({"translation":{"style":{"chars":{"size":size}}}}),
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn add_page(
        &mut self,
        op: usize,
        id: Option<&Ref>,
        index: usize,
        size: Option<Size>,
        background: Option<&Hash>,
        region: Option<Rect>,
        name: Option<&str>,
    ) -> Result<()> {
        // A page made from a file takes the size of what it shows of it.
        let (size, background) = match (size, background) {
            (Some(size), None) if region.is_none() => (size, None),
            (None, Some(file)) => {
                let background = Background {
                    file: *file,
                    visible: true,
                    region,
                };
                (self.shown(op, &background)?, Some(background))
            }
            _ => {
                return Err(Error::invalid(
                    op,
                    "a page takes a size or a background, and a region only with a background",
                ));
            }
        };
        self.create_page(op, id, index, size, background, name)
    }

    pub(super) fn create_page(
        &mut self,
        op: usize,
        id: Option<&Ref>,
        index: usize,
        size: Size,
        background: Option<Background>,
        name: Option<&str>,
    ) -> Result<()> {
        if size.width == 0 || size.height == 0 {
            return Err(Error::invalid(op, "a page needs a nonzero size"));
        }
        if index > self.project.order.len() {
            return Err(Error::invalid(
                op,
                format!("index {index} is past the last page"),
            ));
        }
        let (uuid, label) = self.new_id(op, id)?;
        let id = PageId(uuid);
        self.project.order.insert(index, id);
        self.project.pages.insert(
            id,
            Page {
                id,
                size,
                background,
                excluded: false,
                detected: None,
                name: name.map(str::to_owned),
                layers: Vec::new(),
            },
        );
        self.created.push(Created::Page { id, label });
        Ok(())
    }

    pub(super) fn move_page(&mut self, op: usize, page: &Ref, index: usize) -> Result<()> {
        let id = self.page(page)?;
        if index >= self.project.order.len() {
            return Err(Error::invalid(
                op,
                format!("index {index} is past the last page"),
            ));
        }
        let order = &mut self.project.order;
        let from = order.index_of(&id).expect("every page is in the order");
        order.remove(from);
        order.insert(index, id);
        Ok(())
    }

    /// A new background must show a part of the page's size.
    pub(super) fn set_background(
        &mut self,
        op: usize,
        page: &Ref,
        background: Option<&Background>,
    ) -> Result<()> {
        let id = self.page(page)?;
        if let Some(background) = background {
            let size = self.shown(op, background)?;
            let page = &self.project.pages[&id];
            if size != page.size {
                return Err(Error::invalid(
                    op,
                    format!(
                        "file {} shows {}×{}, but the page is {}×{}",
                        background.file, size.width, size.height, page.size.width, page.size.height
                    ),
                ));
            }
        }
        let page = self
            .project
            .pages
            .get_mut(&id)
            .expect("the page was just found");
        if page.background.as_ref().map(|old| old.file) != background.map(|new| new.file) {
            page.detected = Some(false);
        }
        page.background = background.copied();
        Ok(())
    }

    /// The size of what `background` shows of its file: the whole file, or
    /// its region, which must lie inside the file and not be empty.
    fn shown(&self, op: usize, background: &Background) -> Result<Size> {
        let file = self.image_size(op, &background.file)?;
        let Some(region) = background.region else {
            return Ok(file);
        };
        let fits = |at: i32, length: u32, within: u32| {
            u32::try_from(at).is_ok_and(|at| {
                length > 0 && at.checked_add(length).is_some_and(|end| end <= within)
            })
        };
        let inside =
            fits(region.x, region.width, file.width) && fits(region.y, region.height, file.height);
        if !inside {
            return Err(Error::invalid(
                op,
                format!(
                    "region {}×{} at {}, {} isn't inside file {}, which is {}×{}",
                    region.width,
                    region.height,
                    region.x,
                    region.y,
                    background.file,
                    file.width,
                    file.height
                ),
            ));
        }
        Ok(Size {
            width: region.width,
            height: region.height,
        })
    }

    /// Its layers and their pixels go with it.
    pub(super) fn remove_page(&mut self, page: &Ref) -> Result<()> {
        let id = self.page(page)?;
        while !self.project.pages[&id].layers.is_empty() {
            let layer = self.project.take(id, &[0]);
            self.forget(&layer);
        }
        self.project.pages.remove(&id);
        self.project.order.retain(|page| *page != id);
        Ok(())
    }
}
