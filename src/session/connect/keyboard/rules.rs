//! The installed xkeyboard-config rules (`rules/evdev.xml`, and `evdev.extras.xml`): the layout
//! and variant codes (`de`, `neo`) for each layout's description ("German (Neo 2)"), which is how
//! GDK names the layout. The rules are read once per process, on the first connect.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use quick_xml::events::Event;

/// XKB layout descriptions mapped to their layout and variant codes (variant empty for the base
/// layout).
pub(super) type RulesIndex = HashMap<String, (String, String)>;

/// The installed rules' [`RulesIndex`], read once; empty when no rules are installed.
pub(super) fn index() -> &'static RulesIndex {
    static INDEX: OnceLock<RulesIndex> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut index = HashMap::new();
        // `XKB_CONFIG_ROOT` (as libxkbcommon reads it), then the usual places.
        let roots = std::env::var_os("XKB_CONFIG_ROOT")
            .map(PathBuf::from)
            .into_iter()
            .chain(["/usr/share/xkeyboard-config-2", "/usr/share/X11/xkb"].map(PathBuf::from));
        let Some(root) = roots
            .map(|root| root.join("rules"))
            .find(|rules| rules.join("evdev.xml").is_file())
        else {
            tracing::warn!("no XKB rules (evdev.xml) found; keyboard layouts are not announced");
            return index;
        };
        for file in ["evdev.xml", "evdev.extras.xml"] {
            let path = root.join(file);
            let result = std::fs::read_to_string(&path).map(|xml| parse_rules(&xml, &mut index));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(path = %path.display(), %error, "could not read XKB rules");
                }
                Err(error) => {
                    tracing::debug!(path = %path.display(), %error, "could not read XKB rules");
                }
            }
        }
        index
    })
}

/// The `configItem` child whose text is being read.
#[derive(Clone, Copy)]
enum Field {
    Name,
    Description,
}

/// Adds the layouts and variants in rules file `xml` to `index`, keeping the first entry for a
/// description that appears twice.
fn parse_rules(xml: &str, index: &mut RulesIndex) -> Result<(), quick_xml::Error> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let (mut in_layout, mut in_variant, mut in_item) = (false, false, false);
    let mut field = None;
    // The `layout` element being read: its code, once its own `configItem` was read.
    let mut layout = String::new();
    // The `configItem` being read: its `name` and `description`, indexed by `Field`.
    let mut item = [String::new(), String::new()];
    loop {
        match reader.read_event()? {
            Event::Start(start) => match start.local_name().as_ref() {
                b"layout" => {
                    in_layout = true;
                    layout.clear();
                }
                b"variant" => in_variant = true,
                b"configItem" => {
                    in_item = true;
                    item.iter_mut().for_each(String::clear);
                }
                b"name" if in_item => field = Some(Field::Name),
                b"description" if in_item => field = Some(Field::Description),
                _ => {}
            },
            Event::Text(text) => {
                if let Some(field) = field {
                    item[field as usize].push_str(&text.decode().unwrap_or_default());
                }
            }
            Event::GeneralRef(reference) => {
                let Some(field) = field else { continue };
                if let Ok(Some(c)) = reference.resolve_char_ref() {
                    item[field as usize].push(c);
                } else if let Some(text) = reference
                    .decode()
                    .ok()
                    .and_then(|entity| quick_xml::escape::resolve_predefined_entity(&entity))
                {
                    item[field as usize].push_str(text);
                }
            }
            Event::End(end) => match end.local_name().as_ref() {
                b"layout" => in_layout = false,
                b"variant" => in_variant = false,
                b"name" | b"description" => field = None,
                b"configItem" => {
                    in_item = false;
                    let [name, description] = &item;
                    if in_layout && !description.is_empty() {
                        let name = name.trim().to_owned();
                        let codes = if in_variant {
                            (layout.clone(), name)
                        } else {
                            layout.clone_from(&name);
                            (name, String::new())
                        };
                        index.entry(description.trim().to_owned()).or_insert(codes);
                    }
                }
                _ => {}
            },
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE xkbConfigRegistry SYSTEM "xkb.dtd">
<xkbConfigRegistry version="1.1">
  <modelList>
    <model><configItem><name>pc105</name><description>Generic 105-key PC</description></configItem></model>
  </modelList>
  <layoutList>
    <layout>
      <configItem>
        <name>us</name>
        <shortDescription>en</shortDescription>
        <description>English (US)</description>
        <languageList><iso639Id>eng</iso639Id></languageList>
      </configItem>
      <variantList>
        <variant><configItem><name>dvorak</name><description>English (Dvorak)</description></configItem></variant>
        <variant><configItem><name>colemak</name><description>English (Colemak)</description></configItem></variant>
      </variantList>
    </layout>
    <layout>
      <configItem><name>de</name><description>German</description></configItem>
      <variantList>
        <variant><configItem><name>neo</name><description>German (Neo 2)</description></configItem></variant>
        <variant><configItem><name>nodeadkeys</name><description>German (no dead keys)</description></configItem></variant>
        <variant><configItem><name>T3</name><description>German (T3 &amp; more)</description></configItem></variant>
      </variantList>
    </layout>
    <layout>
      <configItem><name>jp</name><description>Japanese</description></configItem>
      <variantList/>
    </layout>
  </layoutList>
  <optionList>
    <group allowMultipleSelection="true">
      <configItem><name>grp</name><description>Switching to another layout</description></configItem>
    </group>
  </optionList>
</xkbConfigRegistry>"#;

    fn sample() -> RulesIndex {
        let mut index = HashMap::new();
        parse_rules(RULES, &mut index).unwrap();
        index
    }

    fn codes(layout: &str, variant: &str) -> (String, String) {
        (layout.to_owned(), variant.to_owned())
    }

    #[test]
    fn rules_map_descriptions_to_codes() {
        let index = sample();
        assert_eq!(index["English (US)"], codes("us", ""));
        assert_eq!(index["English (Dvorak)"], codes("us", "dvorak"));
        assert_eq!(index["German"], codes("de", ""));
        assert_eq!(index["German (Neo 2)"], codes("de", "neo"));
        assert_eq!(index["German (T3 & more)"], codes("de", "T3"));
        assert_eq!(index["Japanese"], codes("jp", ""));
        // Models and options are not layouts.
        assert!(!index.contains_key("Generic 105-key PC"));
        assert!(!index.contains_key("Switching to another layout"));
        assert_eq!(index.len(), 8);
    }
}
