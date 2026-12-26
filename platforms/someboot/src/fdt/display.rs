use rdif_image_core::FourCc;

use super::resource::find_enabled_node;
use crate::handoff::protocol::FirmwareDisplay;

pub(crate) fn visit_framebuffers<E>(
    fdt: &fdt_raw::Fdt<'_>,
    mut visit: impl FnMut(FirmwareDisplay) -> Result<(), E>,
) -> Result<(), E> {
    find_enabled_node(fdt, |node, buses| {
        if buses.len() != 2
            || buses[1].name != "chosen"
            || buses[1].ranges.as_ref().is_some_and(|r| !r.is_empty())
            || !node.compatibles().any(|c| c == "simple-framebuffer")
        {
            return None;
        }
        // /chosen describes runtime resources in the root address space.
        let reg = node.reg()?.next()?;
        let fourcc = match node.find_property_str("format")? {
            "x8r8g8b8" => FourCc::XRGB8888,
            "x8b8g8r8" => FourCc::XBGR8888,
            "r5g6b5" => FourCc::RGB565,
            _ => FourCc(0),
        };
        visit(FirmwareDisplay {
            base: reg.address,
            length: reg.size?,
            width: node.find_property("width")?.as_u32()?,
            height: node.find_property("height")?.as_u32()?,
            stride: node.find_property("stride")?.as_u32()?,
            fourcc: fourcc.0,
        })
        .err()
    })
    .map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use fdt_edit::{Fdt, Node, Property};

    use super::*;

    #[test]
    fn chosen_framebuffer_preserves_byte_pitch_and_skips_disabled_outputs() {
        let mut tree = Fdt::new();
        let chosen = tree.add_node(tree.root_id(), Node::new("chosen"));
        for key in ["#address-cells", "#size-cells"] {
            tree.node_mut(chosen)
                .unwrap()
                .set_property(Property::new(key, 1u32.to_be_bytes().to_vec()));
        }
        let id = tree.add_node(chosen, Node::new("framebuffer@1000"));
        for (key, bytes) in [
            ("compatible", b"simple-framebuffer\0".to_vec()),
            ("reg", 0x1000_00001000u64.to_be_bytes().to_vec()),
            ("format", b"r5g6b5\0".to_vec()),
            ("width", 24u32.to_be_bytes().to_vec()),
            ("height", 16u32.to_be_bytes().to_vec()),
            ("stride", 64u32.to_be_bytes().to_vec()),
        ] {
            tree.node_mut(id)
                .unwrap()
                .set_property(Property::new(key, bytes));
        }
        let read = |tree: &Fdt| {
            let bytes = tree.encode();
            let fdt = fdt_raw::Fdt::from_bytes(bytes.as_ref()).unwrap();
            let mut found = None;
            visit_framebuffers(&fdt, |d| {
                found = Some(d);
                Ok::<_, ()>(())
            })
            .unwrap();
            found
        };
        let fb = read(&tree).unwrap();
        assert_eq!((fb.base, fb.length), (4096, 4096));
        let layout = fb.layout().unwrap();
        assert_eq!((layout.stride(), layout.format()), (64, FourCc::RGB565));
        tree.node_mut(id)
            .unwrap()
            .set_property(Property::new("status", b"disabled\0".to_vec()));
        assert!(read(&tree).is_none());
    }
}
