//! The fields of one tenant's catalogue.
//!
//! ```json
//! {"fields": [
//!   {"name": "title", "type": "text"},
//!   {"name": "brand", "type": "keyword", "searchable": true},
//!   {"name": "color", "type": "keyword", "variant": true},
//!   {"name": "price", "type": "number", "variant": true}
//! ]}
//! ```
//!
//! * `text` is searched by words and nothing else.
//! * `keyword` is filtered, faceted and sorted by its exact value; with
//!   `"searchable": true` its words are searched as well.
//! * `number` is filtered by value or range, faceted and sorted.
//! * `"variant": true` (keyword and number only) means the value belongs to
//!   one variant of a product. Conditions on variant fields must all hold
//!   for the same variant.
//!
//! A value may be a JSON array: the field then has several values.

use serde::{Deserialize, Serialize};

use crate::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    Text,
    Keyword,
    Number,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldDef {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: FieldType,
    #[serde(default)]
    pub variant: bool,
    #[serde(default)]
    pub searchable: bool,
}

impl FieldDef {
    /// Whether the field has a column (everything but plain text).
    pub fn is_column(&self) -> bool {
        self.kind != FieldType::Text
    }

    /// Whether the field's words are searched.
    pub fn is_searchable(&self) -> bool {
        self.kind == FieldType::Text || self.searchable
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schema {
    pub fields: Vec<FieldDef>,
}

/// Names with a fixed meaning in a product document.
const RESERVED: [&str; 2] = ["id", "variants"];
const MAX_FIELDS: usize = 1000;

impl Schema {
    pub fn from_json(text: &str) -> Result<Self, Error> {
        let schema: Schema =
            serde_json::from_str(text).map_err(|e| Error::Invalid(format!("schema: {e}")))?;
        schema.validate()?;
        Ok(schema)
    }

    fn validate(&self) -> Result<(), Error> {
        let bad =
            |name: &str, why: &str| Err(Error::Invalid(format!("schema field {name:?}: {why}")));
        if self.fields.len() > MAX_FIELDS {
            return Err(Error::Invalid(format!(
                "schema: more than {MAX_FIELDS} fields"
            )));
        }
        for (i, f) in self.fields.iter().enumerate() {
            if f.name.is_empty() || f.name.len() > 200 || RESERVED.contains(&f.name.as_str()) {
                return bad(&f.name, "empty, too long or reserved name");
            }
            if self.fields[..i].iter().any(|g| g.name == f.name) {
                return bad(&f.name, "defined twice");
            }
            if f.variant && f.is_searchable() {
                return bad(&f.name, "a variant field cannot be searched as text");
            }
            if f.kind == FieldType::Number && f.searchable {
                return bad(&f.name, "a number cannot be searched as text");
            }
        }
        Ok(())
    }

    pub fn field(&self, name: &str) -> Option<&FieldDef> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// The fields whose words are searched, in schema order.
    pub fn searchable(&self) -> impl Iterator<Item = &FieldDef> {
        self.fields.iter().filter(|f| f.is_searchable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_is_read_and_checked() {
        let s = Schema::from_json(
            r#"{"fields":[{"name":"title","type":"text"},
                {"name":"brand","type":"keyword","searchable":true},
                {"name":"price","type":"number","variant":true}]}"#,
        )
        .unwrap();
        assert_eq!(s.fields.len(), 3);
        assert!(s.field("price").unwrap().variant);
        let names: Vec<&str> = s.searchable().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["title", "brand"]);
        for bad in [
            r#"{"fields":[{"name":"id","type":"keyword"}]}"#,
            r#"{"fields":[{"name":"a","type":"keyword"},{"name":"a","type":"number"}]}"#,
            r#"{"fields":[{"name":"a","type":"text","variant":true}]}"#,
            r#"{"fields":[{"name":"a","type":"number","searchable":true}]}"#,
            r#"{"fields":[{"name":"a","type":"date"}]}"#,
            r#"{"fields":[{"name":"a","type":"keyword","boost":2}]}"#,
        ] {
            assert!(
                matches!(Schema::from_json(bad), Err(Error::Invalid(_))),
                "{bad}"
            );
        }
    }
}
