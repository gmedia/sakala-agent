//! Reads Docker CLI output as one JSON object per line.
//!
//! `--format` templates used to print fields separated by tabs, read back by
//! position, so a label holding a tab or a comma shifted every field after it.
//! Here every value goes through Go's `json` function inside a JSON object
//! whose keys are the serde fields of the row that reads it. Only the fields
//! the Agent reads are printed: not `{{json .}}`, because `docker ps` then
//! joins every label into one comma-separated string, and `docker inspect`
//! would hand over `Config.Env`, which holds the workload's secrets.

use std::fmt::Write as _;

use serde::de::DeserializeOwned;

/// Where `docker inspect` keeps a container's or an image's labels.
const CONFIG_LABELS: &str = ".Config.Labels";
/// Where `docker events` keeps the attributes of an event's actor.
const ACTOR_ATTRIBUTES: &str = ".Actor.Attributes";

/// A Go template expression whose value Docker prints as JSON.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Go {
    /// A field path such as `.State.Status`.
    Path(&'static str),
    /// A label in `docker ps`, `""` when the container has none of that key.
    Label(&'static str),
    /// A key of a map such as `.Config.Labels`, `""` when it is missing.
    Index(&'static str, &'static str),
}

impl Go {
    /// A label in `docker inspect`, `""` when missing.
    pub(crate) const fn config_label(key: &'static str) -> Self {
        Self::Index(CONFIG_LABELS, key)
    }

    /// An attribute of the actor of a `docker events` line, `""` when missing.
    pub(crate) const fn event_attribute(key: &'static str) -> Self {
        Self::Index(ACTOR_ATTRIBUTES, key)
    }
}

/// A row of Docker output: one JSON object per container, image, or event.
pub(crate) trait DockerRow: DeserializeOwned {
    /// Each serde key of the row with the expression Docker prints under it.
    const FIELDS: &'static [(&'static str, Go)];

    /// The `--format` template that prints one row per line.
    fn template() -> String {
        template(Self::FIELDS)
    }
}

/// `{"key":{{json <expression>}},...}`. Keys and label keys are constants of
/// this crate, never input, so neither needs quoting beyond the literal quotes.
fn template(fields: &[(&str, Go)]) -> String {
    let mut template = String::from("{");
    for (position, (key, value)) in fields.iter().enumerate() {
        if position > 0 {
            template.push(',');
        }
        let _ = match value {
            Go::Path(path) => write!(template, "\"{key}\":{{{{json {path}}}}}"),
            Go::Label(label) => write!(template, "\"{key}\":{{{{json (.Label \"{label}\")}}}}"),
            Go::Index(map, entry) => {
                write!(template, "\"{key}\":{{{{json (index {map} \"{entry}\")}}}}")
            }
        };
    }
    template.push('}');
    template
}

/// Each non-blank line of `stdout` as one `T`, in order.
pub(crate) fn rows<'a, T: DeserializeOwned + 'a>(
    stdout: &'a str,
) -> impl Iterator<Item = serde_json::Result<T>> + 'a {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
}

/// The one row `docker inspect` prints for a single container.
pub(crate) fn row<T: DeserializeOwned>(stdout: &str) -> serde_json::Result<T> {
    serde_json::from_str(stdout.trim())
}

/// Fails unless the template of `T` prints exactly the keys `T` reads. A key
/// that differs from its serde field would otherwise read as a missing label.
#[cfg(test)]
pub(crate) fn assert_template_keys<T: DockerRow>() {
    use std::collections::BTreeSet;

    let printed = T::FIELDS
        .iter()
        .map(|(key, _)| *key)
        .collect::<BTreeSet<_>>();
    let read = struct_fields::<T>()
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    assert_eq!(printed, read, "{}", std::any::type_name::<T>());
}

/// The field names serde derived for `T`, which it hands to the deserializer.
#[cfg(test)]
fn struct_fields<T: DeserializeOwned>() -> &'static [&'static str] {
    use serde::de::{self, Deserializer, Error as _, Visitor};

    struct Probe<'a>(&'a mut &'static [&'static str]);

    impl<'de> Deserializer<'de> for Probe<'_> {
        type Error = de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
            Err(Self::Error::custom("not a struct"))
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Self::Error> {
            *self.0 = fields;
            Err(Self::Error::custom("probed"))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    let mut fields: &'static [&'static str] = &[];
    let _ = T::deserialize(Probe(&mut fields));
    fields
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::{DockerRow, Go, assert_template_keys, rows};

    #[derive(Debug, Deserialize, Eq, PartialEq)]
    struct Example {
        id: String,
        role: String,
    }

    impl DockerRow for Example {
        const FIELDS: &'static [(&'static str, Go)] = &[
            ("id", Go::Path(".ID")),
            ("role", Go::Label("dev.sakala.role")),
        ];
    }

    #[test]
    fn a_template_prints_the_keys_its_row_reads() {
        assert_template_keys::<Example>();
    }

    #[test]
    #[should_panic(expected = "Renamed")]
    fn a_key_the_row_does_not_read_is_caught() {
        #[derive(Deserialize)]
        struct Renamed {
            #[allow(dead_code)]
            id: String,
        }
        impl DockerRow for Renamed {
            const FIELDS: &'static [(&'static str, Go)] = &[("ID", Go::Path(".ID"))];
        }
        assert_template_keys::<Renamed>();
    }

    #[test]
    fn every_value_goes_through_json() {
        assert_eq!(
            Example::template(),
            r#"{"id":{{json .ID}},"role":{{json (.Label "dev.sakala.role")}}}"#
        );
        assert_eq!(
            super::template(&[
                ("process", Go::config_label("dev.sakala.process")),
                ("exit_code", Go::event_attribute("exitCode")),
            ]),
            r#"{"process":{{json (index .Config.Labels "dev.sakala.process")}},"exit_code":{{json (index .Actor.Attributes "exitCode")}}}"#
        );
    }

    #[test]
    fn blank_lines_are_skipped_and_each_other_line_is_read() {
        let read = rows::<Example>("{\"id\":\"a\",\"role\":\"\"}\n\n  \nnot json\n")
            .map(Result::ok)
            .collect::<Vec<_>>();

        assert_eq!(
            read,
            vec![
                Some(Example {
                    id: "a".to_owned(),
                    role: String::new(),
                }),
                None,
            ]
        );
    }
}
