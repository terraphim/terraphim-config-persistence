//! Writes a Document and a Thesaurus through terraphim_persistence 1.23.1's
//! `Persistable` into the sqlite profile named by the settings at
//! `TERRAPHIM_SETTINGS_PATH`.
use terraphim_persistence::Persistable;
use terraphim_types::{Document, NormalizedTerm, NormalizedTermValue, Thesaurus};

#[tokio::main]
async fn main() {
    let doc = Document {
        id: "fixture-document".to_string(),
        title: "Fixture written by terraphim_persistence 1.23.1".to_string(),
        body: "Body of the fixture document.".to_string(),
        url: "fixture://document".to_string(),
        ..Default::default()
    };
    doc.save().await.expect("save document");
    let mut thesaurus = Thesaurus::new("Fixture Thesaurus".to_string());
    thesaurus.insert(
        NormalizedTermValue::from("rust"),
        NormalizedTerm::new(1, NormalizedTermValue::from("rust")),
    );
    thesaurus.save().await.expect("save thesaurus");
    println!("{} {}", doc.get_key(), thesaurus.get_key());
}
