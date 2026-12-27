//! CDs and floppies while a checkpoint is restored.
//!
//! libvirt puts a new file over every disk when it goes back to a checkpoint, also over a CD: beside the ISO image of
//! the user, or it fails because it may not write there. Empty drives are left alone, so the drives are emptied in the
//! checkpoint's definition for that moment.

use anyhow::Result;
use roxmltree::{Document, Node};

/// What lay in a drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Medium {
    /// Name of the drive in the definition, such as `sda`.
    pub target: String,
    /// `<source …/>`
    source: String,
    /// The whole `<disk>` element.
    pub disk: String,
}

/// The drives with a removable medium in `<domain>` of a checkpoint, with their place in the text.
fn drives<'a>(doc: &'a Document) -> impl Iterator<Item = Node<'a, 'a>> {
    doc.root_element()
        .children()
        .filter(|n| n.has_tag_name("domain"))
        .flat_map(|domain| domain.descendants())
        .filter(|n| n.has_tag_name("disk") && matches!(n.attribute("device"), Some("cdrom" | "floppy")))
}

fn child<'a>(node: &Node<'a, 'a>, name: &str) -> Option<Node<'a, 'a>> {
    node.children().find(|c| c.has_tag_name(name))
}

/// The definition of a checkpoint with empty drives, and what lay in them.
pub fn take_out(xml: &str) -> Result<(String, Vec<Medium>)> {
    let doc = Document::parse(xml)?;
    let (mut media, mut cuts) = (Vec::new(), Vec::new());
    for drive in drives(&doc) {
        let Some(source) = child(&drive, "source") else { continue };
        let Some(target) = child(&drive, "target").and_then(|t| t.attribute("dev")) else { continue };
        media.push(Medium {
            target: target.to_owned(),
            source: xml[source.range()].to_owned(),
            disk: xml[drive.range()].to_owned(),
        });
        cuts.push(source.range());
        cuts.extend(child(&drive, "backingStore").map(|n| n.range()));
    }
    cuts.sort_by_key(|cut| cut.start);
    let mut text = xml.to_owned();
    for cut in cuts.into_iter().rev() {
        text.replace_range(cut, "");
    }
    Ok((text, media))
}

/// Puts the media back into the empty drives of a checkpoint's definition.
pub fn put_back(xml: &str, media: &[Medium]) -> Result<String> {
    let doc = Document::parse(xml)?;
    let mut text = xml.to_owned();
    let mut places: Vec<(usize, &str)> = drives(&doc)
        .filter(|drive| child(drive, "source").is_none())
        .filter_map(|drive| {
            let target = child(&drive, "target")?;
            let medium = media.iter().find(|m| Some(m.target.as_str()) == target.attribute("dev"))?;
            Some((target.range().start, medium.source.as_str()))
        })
        .collect();
    places.sort_by_key(|(at, _)| *at);
    for (at, source) in places.into_iter().rev() {
        text.insert_str(at, source);
    }
    Ok(text)
}

/// The name that QEMU knows the drive `target` by, from the definition of the running VM.
pub fn alias(xml: &str, target: &str) -> Result<Option<String>> {
    let doc = Document::parse(xml)?;
    Ok(doc
        .descendants()
        .filter(|n| n.has_tag_name("disk"))
        .find(|n| child(n, "target").and_then(|t| t.attribute("dev")) == Some(target))
        .and_then(|n| child(&n, "alias")?.attribute("name").map(str::to_owned)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CD: &str = "<disk type='file' device='cdrom'><driver name='qemu' type='raw'/><source file='/iso/a.iso'/>\
                      <target dev='sda' bus='sata'/><readonly/></disk>";
    const DISK: &str =
        "<disk type='file' device='disk'><source file='/vm/a.qcow2'/><target dev='sdb' bus='sata'/></disk>";
    const EMPTY: &str = "<disk type='file' device='cdrom'><target dev='sdc' bus='sata'/><readonly/></disk>";

    #[test]
    fn media_come_out_and_go_back() {
        let xml = format!(
            "<domainsnapshot><name>x</name><domain><devices>{CD}{DISK}{EMPTY}</devices></domain>\
             <inactiveDomain><devices>{CD}{DISK}</devices></inactiveDomain></domainsnapshot>"
        );
        let (without, media) = take_out(&xml).unwrap();
        assert_eq!(media.len(), 1);
        assert_eq!((media[0].target.as_str(), media[0].disk.as_str()), ("sda", CD));
        // The next boot keeps its CD, and disks keep their file.
        assert_eq!(without.matches("/iso/a.iso").count(), 1);
        assert_eq!(without.matches("/vm/a.qcow2").count(), 2);
        assert_eq!(put_back(&without, &media).unwrap(), xml);
        assert_eq!(put_back(&xml, &media).unwrap(), xml);
    }

    #[test]
    fn a_drive_has_a_name_in_qemu() {
        let xml = format!(
            "<domain><devices>{DISK}{}</devices></domain>",
            CD.replace("<readonly/>", "<readonly/><alias name='sata0-0-0'/>")
        );
        assert_eq!(alias(&xml, "sda").unwrap().as_deref(), Some("sata0-0-0"));
        assert_eq!(alias(&xml, "sdb").unwrap(), None);
    }
}
