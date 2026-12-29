//! Text-search object catalog, default parser, dictionaries and stemming.
//!
//! PostgreSQL stores parsers, templates, dictionaries and configurations in
//! `pg_ts_*` catalogs. The server keeps the user-created objects in its DDL
//! metadata and installs them through [`set_text_search_provider`]; this
//! module combines them with the built-in objects that `initdb` creates.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::FuncError;

/// OID of the built-in `default` parser.
pub const BUILTIN_PARSER_DEFAULT: u32 = 3722;
/// OID of the built-in `simple` template.
pub const BUILTIN_TEMPLATE_SIMPLE: u32 = 3727;
/// OID of the built-in `synonym` template.
pub const BUILTIN_TEMPLATE_SYNONYM: u32 = 3730;
/// OID of the built-in `ispell` template.
pub const BUILTIN_TEMPLATE_ISPELL: u32 = 3733;
/// OID of the built-in `thesaurus` template.
pub const BUILTIN_TEMPLATE_THESAURUS: u32 = 3742;
/// OID of the built-in `snowball` template.
pub const BUILTIN_TEMPLATE_SNOWBALL: u32 = 3743;
/// OID of the built-in `simple` configuration.
pub const BUILTIN_CONFIG_SIMPLE: u32 = 3748;
/// OID of the built-in `simple` dictionary.
pub const BUILTIN_DICTIONARY_SIMPLE: u32 = 3765;
/// OID of the built-in `english` configuration.
pub const BUILTIN_CONFIG_ENGLISH: u32 = 3749;
/// OID of the built-in `english_stem` dictionary.
pub const BUILTIN_DICTIONARY_ENGLISH_STEM: u32 = 3766;

/// First OID assigned to user-created text search objects.
pub const FIRST_TEXT_SEARCH_OID: u32 = 16_384;

/// Languages with snowball configurations, in PostgreSQL's initdb order.
const SNOWBALL_LANGUAGES: [&str; 29] = [
    "arabic",
    "armenian",
    "basque",
    "catalan",
    "danish",
    "dutch",
    "english",
    "estonian",
    "finnish",
    "french",
    "german",
    "greek",
    "hindi",
    "hungarian",
    "indonesian",
    "irish",
    "italian",
    "lithuanian",
    "nepali",
    "norwegian",
    "portuguese",
    "romanian",
    "russian",
    "serbian",
    "spanish",
    "swedish",
    "tamil",
    "turkish",
    "yiddish",
];

/// Languages whose stopword lists are available.
const STOPWORD_LANGUAGES: [&str; 15] = [
    "danish",
    "dutch",
    "english",
    "finnish",
    "french",
    "german",
    "hungarian",
    "italian",
    "nepali",
    "norwegian",
    "portuguese",
    "russian",
    "spanish",
    "swedish",
    "turkish",
];

/// PostgreSQL's English stopword list (`english.stop`).
const ENGLISH_STOPWORDS: &str = "i me my myself we our ours ourselves you your yours yourself \
yourselves he him his himself she her hers herself it its itself they them their theirs \
themselves what which who whom this that these those am is are was were be been being have has \
had having do does did doing a an the and but if or because as until while of at by for with \
about against between into through during before after above below to from up down in out on \
off over under again further then once here there when where why how all any both each few \
more most other some such no nor not only own same so than too very s t can will just don \
should now";

/// One token type reported by `ts_token_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenType {
    /// Numeric token type id.
    pub id: i32,
    /// Short alias such as `asciiword`.
    pub alias: &'static str,
    /// Human-readable description.
    pub description: &'static str,
}

/// The token types produced by PostgreSQL's default parser.
pub const DEFAULT_TOKEN_TYPES: [TokenType; 23] = [
    TokenType {
        id: 1,
        alias: "asciiword",
        description: "Word, all ASCII",
    },
    TokenType {
        id: 2,
        alias: "word",
        description: "Word, all letters",
    },
    TokenType {
        id: 3,
        alias: "numword",
        description: "Word, letters and digits",
    },
    TokenType {
        id: 4,
        alias: "email",
        description: "Email address",
    },
    TokenType {
        id: 5,
        alias: "url",
        description: "URL",
    },
    TokenType {
        id: 6,
        alias: "host",
        description: "Host",
    },
    TokenType {
        id: 7,
        alias: "sfloat",
        description: "Scientific notation",
    },
    TokenType {
        id: 8,
        alias: "version",
        description: "Version number",
    },
    TokenType {
        id: 9,
        alias: "hword_numpart",
        description: "Hyphenated word part, letters and digits",
    },
    TokenType {
        id: 10,
        alias: "hword_part",
        description: "Hyphenated word part, all letters",
    },
    TokenType {
        id: 11,
        alias: "hword_asciipart",
        description: "Hyphenated word part, all ASCII",
    },
    TokenType {
        id: 12,
        alias: "blank",
        description: "Space symbols",
    },
    TokenType {
        id: 13,
        alias: "tag",
        description: "XML tag",
    },
    TokenType {
        id: 14,
        alias: "protocol",
        description: "Protocol head",
    },
    TokenType {
        id: 15,
        alias: "numhword",
        description: "Hyphenated word, letters and digits",
    },
    TokenType {
        id: 16,
        alias: "asciihword",
        description: "Hyphenated word, all ASCII",
    },
    TokenType {
        id: 17,
        alias: "hword",
        description: "Hyphenated word, all letters",
    },
    TokenType {
        id: 18,
        alias: "url_path",
        description: "URL path",
    },
    TokenType {
        id: 19,
        alias: "file",
        description: "File or path name",
    },
    TokenType {
        id: 20,
        alias: "float",
        description: "Decimal notation",
    },
    TokenType {
        id: 21,
        alias: "int",
        description: "Signed integer",
    },
    TokenType {
        id: 22,
        alias: "uint",
        description: "Unsigned integer",
    },
    TokenType {
        id: 23,
        alias: "entity",
        description: "XML entity",
    },
];

/// Returns the token type entry for `id`.
pub fn token_type(id: i32) -> Option<&'static TokenType> {
    DEFAULT_TOKEN_TYPES.iter().find(|entry| entry.id == id)
}

/// Returns the token type id for `alias`.
pub fn token_type_id(alias: &str) -> Option<i32> {
    let alias = alias.trim().to_ascii_lowercase();
    DEFAULT_TOKEN_TYPES
        .iter()
        .find(|entry| entry.alias == alias)
        .map(|entry| entry.id)
}

/// One user-created text search dictionary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextSearchDictionary {
    /// Dictionary OID.
    pub oid: u32,
    /// Unqualified dictionary name.
    pub name: String,
    /// Template name.
    pub template: String,
    /// Template init options, with lower-case keys.
    pub options: BTreeMap<String, String>,
}

/// One user-created text search configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextSearchConfiguration {
    /// Configuration OID.
    pub oid: u32,
    /// Unqualified configuration name.
    pub name: String,
    /// Parser OID.
    pub parser: u32,
    /// Token type id to ordered dictionary OIDs.
    pub mappings: BTreeMap<i32, Vec<u32>>,
}

/// One user-created text search parser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextSearchParser {
    /// Parser OID.
    pub oid: u32,
    /// Unqualified parser name.
    pub name: String,
}

/// One user-created text search template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextSearchTemplate {
    /// Template OID.
    pub oid: u32,
    /// Unqualified template name.
    pub name: String,
}

/// User-created text search objects stored by the server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextSearchCatalog {
    /// User-created dictionaries.
    pub dictionaries: Vec<TextSearchDictionary>,
    /// User-created configurations.
    pub configurations: Vec<TextSearchConfiguration>,
    /// User-created parsers.
    pub parsers: Vec<TextSearchParser>,
    /// User-created templates.
    pub templates: Vec<TextSearchTemplate>,
}

impl TextSearchCatalog {
    /// Returns the next unused OID for a text search object.
    pub fn next_oid(&self) -> u32 {
        let mut next = FIRST_TEXT_SEARCH_OID;
        for dictionary in &self.dictionaries {
            next = next.max(dictionary.oid.saturating_add(1));
        }
        for configuration in &self.configurations {
            next = next.max(configuration.oid.saturating_add(1));
        }
        for parser in &self.parsers {
            next = next.max(parser.oid.saturating_add(1));
        }
        for template in &self.templates {
            next = next.max(template.oid.saturating_add(1));
        }
        next
    }

    /// Finds a user-created dictionary by name.
    pub fn find_dictionary(&self, name: &str) -> Option<&TextSearchDictionary> {
        let name = normalized_name(name);
        self.dictionaries
            .iter()
            .find(|dictionary| dictionary.name == name)
    }

    /// Finds a user-created configuration by name.
    pub fn find_configuration(&self, name: &str) -> Option<&TextSearchConfiguration> {
        let name = normalized_name(name);
        self.configurations
            .iter()
            .find(|configuration| configuration.name == name)
    }

    /// Finds a mutable user-created configuration by name.
    pub fn find_configuration_mut(&mut self, name: &str) -> Option<&mut TextSearchConfiguration> {
        let name = normalized_name(name);
        self.configurations
            .iter_mut()
            .find(|configuration| configuration.name == name)
    }

    /// Finds a user-created parser by name.
    pub fn find_parser(&self, name: &str) -> Option<&TextSearchParser> {
        let name = normalized_name(name);
        self.parsers.iter().find(|parser| parser.name == name)
    }

    /// Finds a user-created template by name.
    pub fn find_template(&self, name: &str) -> Option<&TextSearchTemplate> {
        let name = normalized_name(name);
        self.templates.iter().find(|template| template.name == name)
    }

    /// Creates a dictionary, returning its OID.
    pub fn create_dictionary(
        &mut self,
        name: &str,
        template: Option<&str>,
        options: &[(String, String)],
    ) -> Result<u32, FuncError> {
        let name = normalized_name(name);
        if self.dictionary_exists(&name) {
            return Err(FuncError::Runtime {
                sqlstate: "42710",
                message: format!("text search dictionary \"{name}\" already exists"),
            });
        }
        let template = template
            .map(normalized_name)
            .ok_or_else(|| FuncError::Runtime {
                sqlstate: "22023",
                message: "text search template is required".to_owned(),
            })?;
        if !self.template_exists(&template) {
            return Err(text_search_missing("text search template", &template));
        }
        let oid = self.next_oid();
        let mut options_map = BTreeMap::new();
        for (key, value) in options {
            options_map.insert(key.trim().to_ascii_lowercase(), value.clone());
        }
        self.dictionaries.push(TextSearchDictionary {
            oid,
            name,
            template,
            options: options_map,
        });
        Ok(oid)
    }

    /// Returns whether a dictionary exists, including built-ins.
    pub fn dictionary_exists(&self, name: &str) -> bool {
        let name = normalized_name(name);
        builtin_dictionary(&name).is_some() || self.find_dictionary(&name).is_some()
    }

    /// Returns whether a template exists, including built-ins.
    pub fn template_exists(&self, name: &str) -> bool {
        let name = normalized_name(name);
        builtin_template(&name).is_some() || self.find_template(&name).is_some()
    }

    /// Returns whether a parser exists, including built-ins.
    pub fn parser_exists(&self, name: &str) -> bool {
        let name = normalized_name(name);
        builtin_parser(&name).is_some() || self.find_parser(&name).is_some()
    }

    /// Returns whether a configuration exists, including built-ins.
    pub fn configuration_exists(&self, name: &str) -> bool {
        let name = normalized_name(name);
        builtin_configuration(&name).is_some() || self.find_configuration(&name).is_some()
    }

    /// Creates a parser, returning its OID.
    pub fn create_parser(&mut self, name: &str) -> Result<u32, FuncError> {
        let name = normalized_name(name);
        if self.parser_exists(&name) {
            return Err(FuncError::Runtime {
                sqlstate: "42710",
                message: format!("text search parser \"{name}\" already exists"),
            });
        }
        let oid = self.next_oid();
        self.parsers.push(TextSearchParser {
            oid,
            name: name.clone(),
        });
        Ok(oid)
    }

    /// Creates a template, returning its OID.
    pub fn create_template(&mut self, name: &str) -> Result<u32, FuncError> {
        let name = normalized_name(name);
        if self.template_exists(&name) {
            return Err(FuncError::Runtime {
                sqlstate: "42710",
                message: format!("text search template \"{name}\" already exists"),
            });
        }
        let oid = self.next_oid();
        self.templates.push(TextSearchTemplate {
            oid,
            name: name.clone(),
        });
        Ok(oid)
    }

    /// Creates a configuration, returning its OID.
    pub fn create_configuration(
        &mut self,
        name: &str,
        parser: Option<&str>,
    ) -> Result<u32, FuncError> {
        let name = normalized_name(name);
        if self.configuration_exists(&name) {
            return Err(FuncError::Runtime {
                sqlstate: "42710",
                message: format!("text search configuration \"{name}\" already exists"),
            });
        }
        let parser_name = parser
            .map(normalized_name)
            .ok_or_else(|| FuncError::Runtime {
                sqlstate: "22023",
                message: "text search parser is required".to_owned(),
            })?;
        let parser_oid = resolve_parser_name_with(self, &parser_name)
            .ok_or_else(|| text_search_missing("text search parser", &parser_name))?;
        let oid = self.next_oid();
        self.configurations.push(TextSearchConfiguration {
            oid,
            name: name.clone(),
            parser: parser_oid,
            mappings: BTreeMap::new(),
        });
        Ok(oid)
    }

    /// Alters dictionary options.
    pub fn alter_dictionary(
        &mut self,
        name: &str,
        options: &[(String, String)],
    ) -> Result<(), FuncError> {
        let name = normalized_name(name);
        let dictionary = self
            .dictionaries
            .iter_mut()
            .find(|dictionary| dictionary.name == name);
        let Some(dictionary) = dictionary else {
            if builtin_dictionary(&name).is_some() {
                return Err(FuncError::Runtime {
                    sqlstate: "0A000",
                    message: format!("cannot alter text search dictionary \"{name}\""),
                });
            }
            return Err(text_search_missing("text search dictionary", &name));
        };
        for (key, value) in options {
            dictionary
                .options
                .insert(key.trim().to_ascii_lowercase(), value.clone());
        }
        Ok(())
    }

    /// Drops a user-created dictionary.
    pub fn drop_dictionary(&mut self, name: &str) -> Result<(), FuncError> {
        let name = normalized_name(name);
        let before = self.dictionaries.len();
        self.dictionaries
            .retain(|dictionary| dictionary.name != name);
        if self.dictionaries.len() == before {
            return Err(text_search_missing("text search dictionary", &name));
        }
        Ok(())
    }

    /// Drops a user-created configuration.
    pub fn drop_configuration(&mut self, name: &str) -> Result<(), FuncError> {
        let name = normalized_name(name);
        let before = self.configurations.len();
        self.configurations
            .retain(|configuration| configuration.name != name);
        if self.configurations.len() == before {
            return Err(text_search_missing("text search configuration", &name));
        }
        Ok(())
    }

    /// Drops a user-created parser.
    pub fn drop_parser(&mut self, name: &str) -> Result<(), FuncError> {
        let name = normalized_name(name);
        let before = self.parsers.len();
        self.parsers.retain(|parser| parser.name != name);
        if self.parsers.len() == before {
            return Err(text_search_missing("text search parser", &name));
        }
        Ok(())
    }

    /// Drops a user-created template.
    pub fn drop_template(&mut self, name: &str) -> Result<(), FuncError> {
        let name = normalized_name(name);
        let before = self.templates.len();
        self.templates.retain(|template| template.name != name);
        if self.templates.len() == before {
            return Err(text_search_missing("text search template", &name));
        }
        Ok(())
    }
}

/// Callback returning the current user-created text search catalog.
pub type TextSearchProvider = Arc<dyn Fn() -> TextSearchCatalog + Send + Sync>;

thread_local! {
    /// Per-thread text search catalog provider.
    static TEXT_SEARCH_PROVIDER: RefCell<Option<TextSearchProvider>> =
        const { RefCell::new(None) };
}

/// Installs the text search catalog provider for the current thread.
///
/// Passing `None` clears the provider and restores the built-in catalog.
pub fn set_text_search_provider(provider: Option<TextSearchProvider>) {
    TEXT_SEARCH_PROVIDER.with(|slot| *slot.borrow_mut() = provider);
}

/// Returns a snapshot of user-created text search objects.
pub fn text_search_catalog() -> TextSearchCatalog {
    TEXT_SEARCH_PROVIDER.with(|slot| {
        slot.borrow()
            .as_ref()
            .map_or_else(TextSearchCatalog::default, |provider| provider())
    })
}

/// Strips a schema qualification and normalizes an object name.
pub fn normalized_name(name: &str) -> String {
    let name = name.trim();
    let short = name.rsplit('.').next().unwrap_or(name);
    short.trim_matches('"').to_ascii_lowercase()
}

/// Builds an "object does not exist" error (SQLSTATE 42704).
fn text_search_missing(kind: &str, name: &str) -> FuncError {
    FuncError::Runtime {
        sqlstate: "42704",
        message: format!("{kind} \"{name}\" does not exist"),
    }
}

/// Builds the built-in `simple` dictionary.
fn builtin_simple_dictionary() -> TextSearchDictionary {
    TextSearchDictionary {
        oid: BUILTIN_DICTIONARY_SIMPLE,
        name: "simple".to_owned(),
        template: "simple".to_owned(),
        options: BTreeMap::new(),
    }
}

/// Returns the built-in snowball dictionary with the given language.
pub fn builtin_snowball_dictionary(language: &str) -> Option<TextSearchDictionary> {
    if !SNOWBALL_LANGUAGES.contains(&language) {
        return None;
    }
    let mut options = BTreeMap::new();
    options.insert("language".to_owned(), language.to_owned());
    if STOPWORD_LANGUAGES.contains(&language) {
        options.insert("stopwords".to_owned(), language.to_owned());
    }
    Some(TextSearchDictionary {
        oid: builtin_dictionary_oid(language),
        name: format!("{language}_stem"),
        template: "snowball".to_owned(),
        options,
    })
}

/// Deterministic OID for a built-in snowball dictionary.
fn builtin_dictionary_oid(language: &str) -> u32 {
    if language == "english" {
        return BUILTIN_DICTIONARY_ENGLISH_STEM;
    }
    let index = SNOWBALL_LANGUAGES
        .iter()
        .position(|candidate| *candidate == language)
        .unwrap_or(0) as u32;
    5000 + index
}

/// Deterministic OID for a built-in language configuration.
fn builtin_configuration_oid(language: &str) -> u32 {
    if language == "english" {
        return BUILTIN_CONFIG_ENGLISH;
    }
    let index = SNOWBALL_LANGUAGES
        .iter()
        .position(|candidate| *candidate == language)
        .unwrap_or(0) as u32;
    6000 + index
}

/// Returns a built-in dictionary by name.
fn builtin_dictionary(name: &str) -> Option<TextSearchDictionary> {
    if name == "simple" {
        return Some(builtin_simple_dictionary());
    }
    let language = name.strip_suffix("_stem")?;
    builtin_snowball_dictionary(language)
}

/// Returns a built-in parser by name.
fn builtin_parser(name: &str) -> Option<TextSearchParser> {
    (name == "default").then(|| TextSearchParser {
        oid: BUILTIN_PARSER_DEFAULT,
        name: "default".to_owned(),
    })
}

/// Returns a built-in template by name.
fn builtin_template(name: &str) -> Option<TextSearchTemplate> {
    let oid = match name {
        "simple" => BUILTIN_TEMPLATE_SIMPLE,
        "synonym" => BUILTIN_TEMPLATE_SYNONYM,
        "ispell" => BUILTIN_TEMPLATE_ISPELL,
        "thesaurus" => BUILTIN_TEMPLATE_THESAURUS,
        "snowball" => BUILTIN_TEMPLATE_SNOWBALL,
        _ => return None,
    };
    Some(TextSearchTemplate {
        oid,
        name: name.to_owned(),
    })
}

/// Returns a built-in configuration by name.
fn builtin_configuration(name: &str) -> Option<TextSearchConfiguration> {
    if name == "simple" {
        let mut mappings = BTreeMap::new();
        for token in (1..=11).chain(15..=22) {
            mappings.insert(token, vec![BUILTIN_DICTIONARY_SIMPLE]);
        }
        return Some(TextSearchConfiguration {
            oid: BUILTIN_CONFIG_SIMPLE,
            name: "simple".to_owned(),
            parser: BUILTIN_PARSER_DEFAULT,
            mappings,
        });
    }
    if !SNOWBALL_LANGUAGES.contains(&name) {
        return None;
    }
    let stem_oid = builtin_dictionary_oid(name);
    let mut mappings = BTreeMap::new();
    for token in [4, 5, 18, 6, 19, 8, 7, 20, 21, 22, 3, 9, 15] {
        mappings.insert(token, vec![BUILTIN_DICTIONARY_SIMPLE]);
    }
    for token in [1, 11, 16, 2, 10, 17] {
        mappings.insert(token, vec![stem_oid]);
    }
    Some(TextSearchConfiguration {
        oid: builtin_configuration_oid(name),
        name: name.to_owned(),
        parser: BUILTIN_PARSER_DEFAULT,
        mappings,
    })
}

/// Returns all built-in dictionaries.
fn builtin_dictionaries() -> Vec<TextSearchDictionary> {
    let mut result = vec![builtin_simple_dictionary()];
    for language in SNOWBALL_LANGUAGES {
        if let Some(dictionary) = builtin_snowball_dictionary(language) {
            result.push(dictionary);
        }
    }
    result
}

/// Returns all built-in configurations.
fn builtin_configurations() -> Vec<TextSearchConfiguration> {
    let mut result = Vec::new();
    for name in ["simple"] {
        if let Some(configuration) = builtin_configuration(name) {
            result.push(configuration);
        }
    }
    for language in SNOWBALL_LANGUAGES {
        if let Some(configuration) = builtin_configuration(language) {
            result.push(configuration);
        }
    }
    result
}

/// Returns all text search configurations: built-ins followed by user-created
/// ones from the installed catalog provider.
pub fn all_configurations() -> Vec<TextSearchConfiguration> {
    let mut configurations = builtin_configurations();
    configurations.extend(text_search_catalog().configurations);
    configurations
}

/// Resolves a dictionary name using `catalog`.
pub fn resolve_dictionary_name_with(catalog: &TextSearchCatalog, name: &str) -> Option<u32> {
    let name = normalized_name(name);
    if let Some(dictionary) = catalog.find_dictionary(&name) {
        return Some(dictionary.oid);
    }
    builtin_dictionary(&name).map(|dictionary| dictionary.oid)
}

/// Resolves a parser name using `catalog`.
pub fn resolve_parser_name_with(catalog: &TextSearchCatalog, name: &str) -> Option<u32> {
    let name = normalized_name(name);
    if let Some(parser) = catalog.find_parser(&name) {
        return Some(parser.oid);
    }
    builtin_parser(&name).map(|parser| parser.oid)
}

/// Resolves a configuration name using `catalog`.
pub fn resolve_configuration_name_with(catalog: &TextSearchCatalog, name: &str) -> Option<u32> {
    let name = normalized_name(name);
    if let Some(configuration) = catalog.find_configuration(&name) {
        return Some(configuration.oid);
    }
    builtin_configuration(&name).map(|configuration| configuration.oid)
}

/// Resolves a dictionary name against the installed provider.
pub fn resolve_dictionary_name(name: &str) -> Option<u32> {
    resolve_dictionary_name_with(&text_search_catalog(), name)
}

/// Resolves a configuration name against the installed provider.
pub fn resolve_configuration_name(name: &str) -> Option<u32> {
    resolve_configuration_name_with(&text_search_catalog(), name)
}

/// Resolves a parser name against the installed provider.
pub fn resolve_parser_name(name: &str) -> Option<u32> {
    resolve_parser_name_with(&text_search_catalog(), name)
}

/// Looks up a dictionary by OID, including built-ins.
pub fn dictionary_by_oid(oid: u32) -> Option<TextSearchDictionary> {
    let catalog = text_search_catalog();
    dictionary_by_oid_with(&catalog, oid)
}

/// Looks up a dictionary by OID using `catalog`.
pub fn dictionary_by_oid_with(
    catalog: &TextSearchCatalog,
    oid: u32,
) -> Option<TextSearchDictionary> {
    if let Some(dictionary) = catalog
        .dictionaries
        .iter()
        .find(|dictionary| dictionary.oid == oid)
    {
        return Some(dictionary.clone());
    }
    if oid == BUILTIN_DICTIONARY_SIMPLE {
        return Some(builtin_simple_dictionary());
    }
    builtin_dictionaries()
        .into_iter()
        .find(|dictionary| dictionary.oid == oid)
}

/// Returns the name of a dictionary OID, including built-ins.
pub fn dictionary_name(oid: u32) -> Option<String> {
    dictionary_by_oid(oid).map(|dictionary| dictionary.name)
}

/// Looks up a parser by OID, including built-ins.
pub fn parser_by_oid(oid: u32) -> Option<TextSearchParser> {
    let catalog = text_search_catalog();
    parser_by_oid_with(&catalog, oid)
}

/// Looks up a parser by OID using `catalog`.
pub fn parser_by_oid_with(catalog: &TextSearchCatalog, oid: u32) -> Option<TextSearchParser> {
    if let Some(parser) = catalog.parsers.iter().find(|parser| parser.oid == oid) {
        return Some(parser.clone());
    }
    builtin_parser("default").filter(|parser| parser.oid == oid)
}

/// Looks up a configuration by OID, including built-ins.
pub fn configuration_by_oid(oid: u32) -> Option<TextSearchConfiguration> {
    let catalog = text_search_catalog();
    configuration_by_oid_with(&catalog, oid)
}

/// Looks up a configuration by OID using `catalog`.
pub fn configuration_by_oid_with(
    catalog: &TextSearchCatalog,
    oid: u32,
) -> Option<TextSearchConfiguration> {
    if let Some(configuration) = catalog
        .configurations
        .iter()
        .find(|configuration| configuration.oid == oid)
    {
        return Some(configuration.clone());
    }
    builtin_configurations()
        .into_iter()
        .find(|configuration| configuration.oid == oid)
}

// ---------------------------------------------------------------------------
// Dictionary lexizing
// ---------------------------------------------------------------------------

/// Returns the stopword list for a language name.
fn stopwords(language: &str) -> &'static [&'static str] {
    if language.eq_ignore_ascii_case("english") {
        static WORDS: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
        return WORDS.get_or_init(|| ENGLISH_STOPWORDS.split_whitespace().collect());
    }
    &[]
}

/// Returns the option value for `key`, case-insensitively.
fn dictionary_option<'a>(dictionary: &'a TextSearchDictionary, key: &str) -> Option<&'a str> {
    dictionary
        .options
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value.as_str())
}

/// Lexizes `token` with `dictionary`.
///
/// Returns `None` when the dictionary has no lexize method or rejects the
/// token, `Some(vec![])` for an empty token or stopword, and `Some(lexemes)`
/// for recognized lexemes.
pub fn lexize(dictionary: &TextSearchDictionary, token: &str) -> Option<Vec<String>> {
    let lowered = token.to_lowercase();
    match dictionary.template.as_str() {
        "simple" => {
            let stop_language = dictionary_option(dictionary, "stopwords").unwrap_or("");
            let is_stopword =
                !lowered.is_empty() && stopwords(stop_language).iter().any(|word| *word == lowered);
            if lowered.is_empty() || is_stopword {
                return Some(Vec::new());
            }
            let accept = match dictionary_option(dictionary, "accept") {
                Some(value) => !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "false" | "f" | "off" | "no" | "0"
                ),
                None => true,
            };
            if accept { Some(vec![lowered]) } else { None }
        }
        "snowball" => {
            let stop_language = dictionary_option(dictionary, "stopwords").unwrap_or("");
            let is_stopword =
                !lowered.is_empty() && stopwords(stop_language).iter().any(|word| *word == lowered);
            if lowered.is_empty() || is_stopword {
                return Some(Vec::new());
            }
            let language = dictionary_option(dictionary, "language")
                .unwrap_or("english")
                .to_ascii_lowercase();
            let lexeme = if language == "english" {
                stem_english(&lowered)
            } else {
                lowered
            };
            Some(vec![lexeme])
        }
        _ => None,
    }
}

/// Lexizes `token` with the dictionary identified by `oid` using `catalog`.
pub fn lexize_oid_with(
    catalog: &TextSearchCatalog,
    oid: u32,
    token: &str,
) -> Result<Option<Vec<String>>, FuncError> {
    let dictionary = dictionary_by_oid_with(catalog, oid).ok_or_else(|| FuncError::Runtime {
        sqlstate: "42704",
        message: format!("cache lookup failed for text search dictionary {oid}"),
    })?;
    Ok(lexize(&dictionary, token))
}

// ---------------------------------------------------------------------------
// English snowball stemmer
// ---------------------------------------------------------------------------

/// Returns whether `character` is an English vowel.
fn is_vowel(character: char) -> bool {
    matches!(character, 'a' | 'e' | 'i' | 'o' | 'u' | 'y')
}

/// Finds the start of region R1.
fn find_r1(chars: &[char]) -> usize {
    let word: String = chars.iter().collect();
    for prefix in ["gener", "commun", "arsen"] {
        if word.starts_with(prefix) {
            return prefix.len();
        }
    }
    let mut index = 0;
    while index < chars.len() && !is_vowel(chars[index]) {
        index += 1;
    }
    while index < chars.len() && is_vowel(chars[index]) {
        index += 1;
    }
    index
}

/// Finds the start of region R2.
fn find_r2(chars: &[char], r1: usize) -> usize {
    let mut index = r1;
    while index < chars.len() && !is_vowel(chars[index]) {
        index += 1;
    }
    while index < chars.len() && is_vowel(chars[index]) {
        index += 1;
    }
    index
}

/// Returns whether `chars` ends with `suffix`.
fn ends_with(chars: &[char], suffix: &str) -> bool {
    let suffix_chars: Vec<char> = suffix.chars().collect();
    chars.ends_with(&suffix_chars)
}

/// Replaces the trailing occurrence of `from` with `to`.
fn replace_suffix(chars: &mut Vec<char>, from: &str, to: &str) {
    let from_len = from.chars().count();
    let new_len = chars.len().saturating_sub(from_len);
    chars.truncate(new_len);
    chars.extend(to.chars());
}

/// Returns whether the prefix before the trailing `suffix_len` chars has a vowel.
fn prefix_has_vowel(chars: &[char], suffix_len: usize) -> bool {
    let end = chars.len().saturating_sub(suffix_len);
    chars[..end].iter().any(|c| is_vowel(*c))
}

/// Returns whether `chars` ends with a short syllable.
fn ends_short_syllable(chars: &[char]) -> bool {
    if chars.len() == 2 {
        return is_vowel(chars[0]) && !is_vowel(chars[1]);
    }
    if chars.len() >= 3 {
        let last = chars[chars.len() - 1];
        let prev = chars[chars.len() - 2];
        let prev2 = chars[chars.len() - 3];
        return !is_vowel(last) && is_vowel(prev) && !is_vowel(prev2);
    }
    false
}

/// Stems an English word following the Snowball English algorithm.
pub fn stem_english(word: &str) -> String {
    const EXCEPTIONS: [(&str, &str); 10] = [
        ("skis", "ski"),
        ("skies", "sky"),
        ("dying", "die"),
        ("lying", "lie"),
        ("tying", "tie"),
        ("idly", "idl"),
        ("gently", "gentl"),
        ("ugly", "ugli"),
        ("early", "earli"),
        ("only", "onli"),
    ];
    const INVARIANTS: [&str; 5] = ["sky", "news", "howe", "atlas", "cosmos"];
    let lower = word.to_lowercase();
    if INVARIANTS.contains(&lower.as_str()) || lower == "bias" || lower == "andes" {
        return lower;
    }
    for (exception, replacement) in EXCEPTIONS {
        if lower == exception {
            return replacement.to_owned();
        }
    }
    let mut chars: Vec<char> = lower.chars().collect();
    if chars.first() == Some(&'\'') {
        chars.remove(0);
    }
    if chars.first() == Some(&'y') {
        chars[0] = 'Y';
    }
    for index in 1..chars.len() {
        if chars[index] == 'y' && is_vowel(chars[index - 1]) {
            chars[index] = 'Y';
        }
    }
    let r1 = find_r1(&chars);
    let r2 = find_r2(&chars, r1);

    // Step 1a.
    if ends_with(&chars, "sses") {
        replace_suffix(&mut chars, "sses", "ss");
    } else if ends_with(&chars, "ied") || ends_with(&chars, "ies") {
        let suffix = if ends_with(&chars, "ied") {
            "ied"
        } else {
            "ies"
        };
        let prefix_len = chars.len() - 3;
        if prefix_len >= 2 {
            replace_suffix(&mut chars, suffix, "i");
        } else {
            replace_suffix(&mut chars, suffix, "ie");
        }
    } else if ends_with(&chars, "us") || ends_with(&chars, "ss") {
        // unchanged
    } else if ends_with(&chars, "s") {
        if prefix_has_vowel(&chars, 1) {
            replace_suffix(&mut chars, "s", "");
        }
    }

    // Step 1b.
    if ends_with(&chars, "eedly") {
        if chars.len() - 5 >= r1 {
            replace_suffix(&mut chars, "eedly", "ee");
        }
    } else if ends_with(&chars, "eed") {
        if chars.len() - 3 >= r1 {
            replace_suffix(&mut chars, "eed", "ee");
        }
    } else {
        let suffix = ["ingly", "edly", "ing", "ed"]
            .iter()
            .find(|suffix| ends_with(&chars, suffix))
            .copied();
        if let Some(suffix) = suffix {
            let suffix_len = suffix.chars().count();
            if prefix_has_vowel(&chars, suffix_len) {
                replace_suffix(&mut chars, suffix, "");
                if ends_with(&chars, "at") || ends_with(&chars, "bl") || ends_with(&chars, "iz") {
                    chars.push('e');
                } else if chars.len() >= 2
                    && chars[chars.len() - 1] == chars[chars.len() - 2]
                    && matches!(
                        chars[chars.len() - 1],
                        'b' | 'd' | 'f' | 'g' | 'm' | 'n' | 'p' | 'r' | 't'
                    )
                {
                    chars.pop();
                } else if ends_short_syllable(&chars) && chars.len() >= r1 {
                    chars.push('e');
                }
            }
        }
    }

    // Step 1c.
    if chars.len() > 2 {
        let last = chars[chars.len() - 1];
        if (last == 'y' || last == 'Y') && !is_vowel(chars[chars.len() - 2]) {
            let index = chars.len() - 1;
            chars[index] = 'i';
        }
    }

    // Step 2.
    const STEP2: [(&str, &str); 20] = [
        ("ational", "ate"),
        ("tional", "tion"),
        ("enci", "ence"),
        ("anci", "ance"),
        ("abli", "able"),
        ("entli", "ent"),
        ("izer", "ize"),
        ("ization", "ize"),
        ("ation", "ate"),
        ("ator", "ate"),
        ("alism", "al"),
        ("aliti", "al"),
        ("alli", "al"),
        ("fulness", "ful"),
        ("ousli", "ous"),
        ("iveness", "ive"),
        ("iviti", "ive"),
        ("biliti", "ble"),
        ("fulli", "ful"),
        ("lessli", "less"),
    ];
    for (suffix, replacement) in STEP2 {
        if ends_with(&chars, suffix) {
            if chars.len() - suffix.chars().count() >= r1 {
                replace_suffix(&mut chars, suffix, replacement);
            }
            break;
        }
    }
    if ends_with(&chars, "ogi") && chars.len() >= 4 && chars[chars.len() - 4] == 'l' {
        let start = chars.len() - 3;
        if start >= r1 {
            replace_suffix(&mut chars, "ogi", "og");
        }
    } else if ends_with(&chars, "li") && chars.len() >= 3 {
        let previous = chars[chars.len() - 3];
        if ('c'..='t').contains(&previous) {
            let start = chars.len() - 2;
            if start >= r1 {
                replace_suffix(&mut chars, "li", "");
            }
        }
    }

    // Step 3.
    const STEP3: [(&str, &str); 9] = [
        ("ational", "ate"),
        ("tional", "tion"),
        ("alize", "al"),
        ("icate", "ic"),
        ("iciti", "ic"),
        ("ical", "ic"),
        ("ful", ""),
        ("ness", ""),
        ("ive", ""),
    ];
    for (suffix, replacement) in STEP3 {
        if ends_with(&chars, suffix) {
            if suffix == "ive" {
                continue;
            }
            if chars.len() - suffix.chars().count() >= r1 {
                replace_suffix(&mut chars, suffix, replacement);
            }
            break;
        }
    }

    // Step 4.
    const STEP4_1: [&str; 17] = [
        "al", "ance", "ence", "er", "ic", "able", "ible", "ant", "ement", "ment", "ent", "ism",
        "ate", "iti", "ous", "ive", "ize",
    ];
    let mut removed = false;
    for suffix in STEP4_1 {
        if ends_with(&chars, suffix) {
            if chars.len() - suffix.chars().count() >= r2 {
                replace_suffix(&mut chars, suffix, "");
            }
            removed = true;
            break;
        }
    }
    if !removed && ends_with(&chars, "ion") {
        if chars.len() >= 4 && matches!(chars[chars.len() - 4], 's' | 't') && chars.len() - 3 >= r2
        {
            replace_suffix(&mut chars, "ion", "");
        }
    }

    // Step 5.
    if ends_with(&chars, "e") {
        let start = chars.len() - 1;
        if start >= r2 || (start >= r1 && !ends_short_syllable(&chars[..start])) {
            replace_suffix(&mut chars, "e", "");
        }
    } else if ends_with(&chars, "l") && chars.len() >= 2 {
        let start = chars.len() - 1;
        if start >= r2 && chars[chars.len() - 2] == 'l' {
            replace_suffix(&mut chars, "l", "");
        }
    }

    chars
        .into_iter()
        .map(|character| if character == 'Y' { 'y' } else { character })
        .collect()
}

// ---------------------------------------------------------------------------
// Default parser tokenizer
// ---------------------------------------------------------------------------

/// Returns whether `character` is an ASCII letter.
fn is_ascii_letter(character: char) -> bool {
    character.is_ascii_alphabetic()
}

/// Returns whether `character` is a URL path character (matching `p_isurlchar`).
fn is_url_char(character: char) -> bool {
    let code = character as u32;
    if !(0x21..0x7F).contains(&code) {
        return false;
    }
    !matches!(
        character,
        '"' | '#' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}'
    )
}

/// Returns the byte length of the character at `pos`.
fn char_len_at(input: &str, pos: usize) -> usize {
    input[pos..].chars().next().map_or(0, char::len_utf8)
}

/// Returns the character at byte offset `pos`.
fn char_at(input: &str, pos: usize) -> Option<char> {
    input[pos..].chars().next()
}

/// Parses a tag starting at `<`, returning its end offset.
fn scan_tag(input: &str, pos: usize) -> Option<usize> {
    let rest = &input[pos..];
    if !rest.starts_with('<') {
        return None;
    }
    let mut chars = rest.char_indices().peekable();
    chars.next();
    let next = chars.peek().map(|(_, c)| *c)?;
    if !(is_ascii_letter(next) || matches!(next, '/' | '!' | '?' | ':' | '_')) {
        return None;
    }
    let comment = rest.starts_with("<!--");
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, character) in rest.char_indices().skip(1) {
        if comment {
            if rest[index..].starts_with("-->") {
                return Some(pos + index + 3);
            }
            continue;
        }
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active_quote {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' => quote = Some(character),
            '>' => return Some(pos + index + 1),
            character
                if character.is_ascii_alphanumeric()
                    || character.is_whitespace()
                    || matches!(
                        character,
                        '=' | '-' | '_' | '#' | '/' | ':' | '.' | '&' | '?' | '%' | '~'
                    ) => {}
            _ => return None,
        }
    }
    None
}

/// Parses an XML entity starting at `&`.
fn scan_entity(input: &str, pos: usize) -> Option<usize> {
    let rest = &input[pos..];
    let inner = rest.strip_prefix('&')?;
    let (body, _) = inner.split_once(';')?;
    if body.is_empty() {
        return None;
    }
    let valid = if let Some(number) = body.strip_prefix('#') {
        if let Some(hex) = number
            .strip_prefix('x')
            .or_else(|| number.strip_prefix('X'))
        {
            !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())
        } else {
            !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
        }
    } else {
        let mut chars = body.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == ':' || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '.' | '-'))
    };
    if valid {
        Some(pos + 1 + body.len() + 1)
    } else {
        None
    }
}

/// Scans an email address starting at `pos`.
fn scan_email(input: &str, pos: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut cursor = pos;
    while cursor < bytes.len()
        && (bytes[cursor].is_ascii_alphanumeric()
            || matches!(bytes[cursor], b'.' | b'_' | b'+' | b'-'))
    {
        cursor += 1;
    }
    if cursor == pos || cursor >= bytes.len() || bytes[cursor] != b'@' {
        return None;
    }
    let domain_start = cursor + 1;
    let mut end = domain_start;
    while end < bytes.len()
        && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'.' | b'-' | b'_'))
    {
        end += 1;
    }
    if end == domain_start {
        return None;
    }
    let domain = &input[domain_start..end];
    if !domain.contains('.') || domain.starts_with('.') || domain.ends_with('.') {
        return None;
    }
    let last_label = domain.rsplit('.').next().unwrap_or("");
    if last_label.len() < 2 || !last_label.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    if domain.split('.').any(str::is_empty) {
        return None;
    }
    Some(end)
}

/// Splits a URL-like span into host and path starting at `start`.
///
/// Returns `(host_end, path_end)` where `path_end > host_end` only when a
/// non-empty URL path follows the host.
fn scan_host_and_path(input: &str, start: usize) -> Option<(usize, Option<usize>)> {
    let bytes = input.as_bytes();
    let mut cursor = start;
    if cursor >= bytes.len() || !bytes[cursor].is_ascii_alphanumeric() {
        return None;
    }
    // Host body: labels of alphanumeric/underscore chars and hyphens separated
    // by single dots.
    loop {
        let label_start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric() || matches!(bytes[cursor], b'_' | b'-'))
        {
            cursor += 1;
        }
        if cursor == label_start {
            break;
        }
        if cursor < bytes.len()
            && bytes[cursor] == b'.'
            && cursor + 1 < bytes.len()
            && bytes[cursor + 1].is_ascii_alphanumeric()
        {
            cursor += 1;
            continue;
        }
        break;
    }
    // Optional port.
    if cursor < bytes.len()
        && bytes[cursor] == b':'
        && cursor + 1 < bytes.len()
        && bytes[cursor + 1].is_ascii_digit()
    {
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
    }
    let host_end = cursor;
    if host_end == start {
        return None;
    }
    // URL path.
    if cursor < bytes.len() && bytes[cursor] == b'/' {
        let slash = cursor;
        cursor += 1;
        while cursor < bytes.len() {
            let character = char_at(input, cursor)?;
            if !is_url_char(character) {
                break;
            }
            cursor += character.len_utf8();
        }
        if cursor > slash + 1 {
            return Some((host_end, Some(cursor)));
        }
    }
    Some((host_end, None))
}

/// Returns whether the labels of a host form a domain (at least one dot and
/// last label of length >= 2).
fn is_domain(text: &str) -> bool {
    if text.contains(':') {
        return true;
    }
    if !text.contains('.') || text.starts_with('.') || text.ends_with('.') {
        return false;
    }
    let labels: Vec<&str> = text.split('.').collect();
    if labels.iter().any(|label| label.is_empty()) {
        return false;
    }
    let last = labels.last().copied().unwrap_or("");
    last.len() >= 2
}

/// Scans an unsigned integer run.
fn scan_digits(bytes: &[u8], start: usize) -> usize {
    let mut cursor = start;
    while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
        cursor += 1;
    }
    cursor
}

/// Scans a numeric token (scientific, version, decimal, integer).
///
/// Returns `(end, token_type)`.
fn scan_number(input: &str, pos: usize) -> Option<(usize, i32)> {
    let bytes = input.as_bytes();
    let mut cursor = pos;
    let signed = matches!(bytes.get(pos), Some(b'+' | b'-'));
    if signed {
        cursor += 1;
    }
    if cursor >= bytes.len() || !bytes[cursor].is_ascii_digit() {
        return None;
    }
    // If followed directly by a letter or underscore after the first digit run
    // and not a decimal/exponent part, this is a word such as `1aew`.
    let digits_end = scan_digits(bytes, cursor);
    // Scientific notation: digits [.] digits e [+-] digits
    let mut scientific_cursor = digits_end;
    if scientific_cursor < bytes.len() && bytes[scientific_cursor] == b'.' {
        let after_dot = scan_digits(bytes, scientific_cursor + 1);
        if after_dot > scientific_cursor + 1 {
            scientific_cursor = after_dot;
        }
    }
    if scientific_cursor < bytes.len() && matches!(bytes[scientific_cursor], b'e' | b'E') {
        let mut exponent = scientific_cursor + 1;
        if exponent < bytes.len() && matches!(bytes[exponent], b'+' | b'-') {
            exponent += 1;
        }
        let exponent_end = scan_digits(bytes, exponent);
        if exponent_end > exponent {
            return Some((exponent_end, 7));
        }
    }
    // Version number: digits.digits.digits...
    if bytes.get(digits_end) == Some(&b'.') {
        let second = scan_digits(bytes, digits_end + 1);
        if second > digits_end + 1 && bytes.get(second) == Some(&b'.') {
            let third = scan_digits(bytes, second + 1);
            if third > second + 1 {
                return Some((third, 8));
            }
        }
        if second > digits_end + 1 {
            // Decimal number; leave a trailing dot for the next token.
            if bytes.get(second).is_some_and(|b| b.is_ascii_alphabetic()) {
                return None;
            }
            return Some((second, 20));
        }
    }
    if bytes
        .get(digits_end)
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        return None;
    }
    if signed {
        Some((digits_end, 21))
    } else {
        Some((digits_end, 22))
    }
}

/// Scans a hyphenated word starting at `pos`, returning its end offset and parts.
fn scan_hyphen_word(input: &str, pos: usize) -> Option<(usize, Vec<(i32, String)>)> {
    let bytes = input.as_bytes();
    let mut cursor = pos;
    let mut parts: Vec<&str> = Vec::new();
    let mut segment_start = pos;
    while cursor < bytes.len() && (bytes[cursor].is_ascii_alphanumeric() || bytes[cursor] >= 0x80) {
        cursor += 1;
    }
    if cursor == pos {
        return None;
    }
    let mut end = cursor;
    while end < bytes.len()
        && bytes[end] == b'-'
        && end + 1 < bytes.len()
        && (bytes[end + 1].is_ascii_alphanumeric() || bytes[end + 1] >= 0x80)
    {
        parts.push(&input[segment_start..end]);
        let next_start = end + 1;
        let mut next_end = next_start;
        while next_end < bytes.len()
            && (bytes[next_end].is_ascii_alphanumeric() || bytes[next_end] >= 0x80)
        {
            next_end += 1;
        }
        if next_end == next_start {
            break;
        }
        segment_start = next_start;
        end = next_end;
    }
    if parts.is_empty() {
        return None;
    }
    parts.push(&input[segment_start..end]);
    let after = bytes.get(end).copied();
    // A trailing dot makes this a file path/number, not a hyphenated word.
    if matches!(after, Some(b'.')) {
        return None;
    }
    if parts
        .iter()
        .any(|part| !part.chars().any(|c| c.is_alphabetic()))
    {
        return None;
    }
    let all_ascii = parts.iter().all(|part| part.is_ascii());
    let all_alpha = parts
        .iter()
        .all(|part| part.chars().all(|c| c.is_alphabetic()));
    let all_numeric = parts
        .iter()
        .any(|part| part.chars().any(|c| c.is_ascii_digit()));
    let hword_type = if all_numeric {
        15
    } else if all_ascii {
        16
    } else {
        17
    };
    let part_type = if all_alpha {
        if all_ascii { 11 } else { 10 }
    } else {
        9
    };
    let mut tokens = vec![(hword_type, input[pos..end].to_owned())];
    for (index, part) in parts.iter().enumerate() {
        if index != 0 {
            tokens.push((12, "-".to_owned()));
        }
        tokens.push((part_type, (*part).to_owned()));
    }
    Some((end, tokens))
}

/// Classifies a plain alphanumeric word.
fn classify_word(word: &str) -> i32 {
    let all_ascii = word.is_ascii();
    let has_digit = word.chars().any(|c| c.is_ascii_digit());
    let has_alpha = word.chars().any(|c| c.is_alphabetic());
    if has_digit && has_alpha {
        3
    } else if has_digit {
        22
    } else if all_ascii {
        if has_alpha { 1 } else { 12 }
    } else {
        2
    }
}

/// Scans a recognized token starting at `pos`.
///
/// Returns the next offset and the emitted tokens, or `None` when the
/// character starts a blank run.
fn scan_recognized(input: &str, pos: usize) -> Option<(usize, Vec<(i32, String)>)> {
    let bytes = input.as_bytes();
    let character = char_at(input, pos)?;
    if character == '<' {
        let end = scan_tag(input, pos)?;
        return Some((end, vec![(13, input[pos..end].to_owned())]));
    }
    if character == '&' {
        let end = scan_entity(input, pos)?;
        return Some((end, vec![(23, input[pos..end].to_owned())]));
    }
    if character.is_ascii_alphanumeric() || character == '_' {
        if let Some(end) = scan_email(input, pos) {
            return Some((end, vec![(4, input[pos..end].to_owned())]));
        }
    }
    // Protocol head: ASCII letters followed by `://`.
    if character.is_ascii_alphabetic() {
        let mut end = pos;
        while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
            end += 1;
        }
        if input[end..].starts_with("://") {
            let protocol_end = end + 3;
            let protocol_text = input[pos..protocol_end].to_owned();
            let mut tokens = vec![(14, protocol_text)];
            if protocol_end < bytes.len()
                && (bytes[protocol_end].is_ascii_alphanumeric())
                && let Some((host_end, path_end)) = scan_host_and_path(input, protocol_end)
            {
                let host = &input[protocol_end..host_end];
                if is_domain(host) || host.chars().any(|c| c.is_ascii_alphabetic()) {
                    if let Some(path_end) = path_end {
                        let url = &input[protocol_end..path_end];
                        let path = &input[host_end..path_end];
                        tokens.push((5, url.to_owned()));
                        tokens.push((6, host.to_owned()));
                        tokens.push((18, path.to_owned()));
                        return Some((path_end, tokens));
                    }
                    if host.contains('.') {
                        tokens.push((6, host.to_owned()));
                        return Some((host_end, tokens));
                    }
                    if path_end.is_none() {
                        // Protocol with a bare word host is not a URL; keep
                        // only the protocol token and continue after it.
                        return Some((protocol_end, tokens));
                    }
                }
            }
            return Some((protocol_end, tokens));
        }
    }
    // Numeric tokens.
    if character.is_ascii_digit() || matches!(character, '+' | '-') {
        if let Some((end, kind)) = scan_number(input, pos) {
            return Some((end, vec![(kind, input[pos..end].to_owned())]));
        }
    }
    // File path starting with '/'.
    if character == '/' {
        let mut end = pos + 1;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric()
                || matches!(bytes[end], b'/' | b'.' | b'_' | b'-' | b'~'))
        {
            end += 1;
        }
        if end > pos + 1 {
            return Some((end, vec![(19, input[pos..end].to_owned())]));
        }
        return None;
    }
    if character == '~' && bytes.get(pos + 1) == Some(&b'/') {
        let mut end = pos + 1;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric()
                || matches!(bytes[end], b'/' | b'.' | b'_' | b'-' | b'~'))
        {
            end += 1;
        }
        if end > pos + 1 {
            return Some((end, vec![(19, input[pos..end].to_owned())]));
        }
    }
    if character.is_alphanumeric() || character == '_' {
        // Hyphenated words.
        if let Some((end, tokens)) = scan_hyphen_word(input, pos) {
            return Some((end, tokens));
        }
        // Initial alphanumeric word.
        let mut end = pos;
        while end < bytes.len() {
            let next = char_at(input, end)?;
            if next.is_alphanumeric() || next == '_' {
                end += next.len_utf8();
            } else {
                break;
            }
        }
        if end == pos {
            return None;
        }
        let next_char = bytes.get(end).copied();
        // Dotted or slash path forms.
        if matches!(next_char, Some(b'.' | b'/')) {
            if let Some((host_end, path_end)) = scan_host_and_path(input, pos) {
                let host = &input[pos..host_end];
                if is_domain(host) || host.contains('.') {
                    if let Some(path_end) = path_end {
                        let url = &input[pos..path_end];
                        let path = &input[host_end..path_end];
                        return Some((
                            path_end,
                            vec![
                                (5, url.to_owned()),
                                (6, host.to_owned()),
                                (18, path.to_owned()),
                            ],
                        ));
                    }
                    if is_domain(host) {
                        return Some((host_end, vec![(6, host.to_owned())]));
                    }
                    return Some((host_end, vec![(19, host.to_owned())]));
                }
            }
            if next_char == Some(b'.') {
                // File-like name with dot, e.g. `gist.h`.
                let mut file_end = end;
                while file_end < bytes.len()
                    && (bytes[file_end].is_ascii_alphanumeric()
                        || matches!(bytes[file_end], b'.' | b'_' | b'-'))
                {
                    file_end += 1;
                }
                while bytes.get(file_end.wrapping_sub(1)) == Some(&b'.') {
                    file_end -= 1;
                }
                if file_end > pos {
                    return Some((file_end, vec![(19, input[pos..file_end].to_owned())]));
                }
            }
        }
        if next_char == Some(b'/') {
            let mut file_end = end + 1;
            while file_end < bytes.len()
                && (bytes[file_end].is_ascii_alphanumeric()
                    || matches!(bytes[file_end], b'/' | b'.' | b'_' | b'-' | b'~'))
            {
                file_end += 1;
            }
            if file_end > end + 1 {
                return Some((file_end, vec![(19, input[pos..file_end].to_owned())]));
            }
        }
        let kind = classify_word(&input[pos..end]);
        return Some((end, vec![(kind, input[pos..end].to_owned())]));
    }
    if character.is_alphanumeric() {
        let mut end = pos;
        while end < bytes.len() {
            let next = char_at(input, end)?;
            if next.is_alphanumeric() || next == '_' {
                end += next.len_utf8();
            } else {
                break;
            }
        }
        let kind = classify_word(&input[pos..end]);
        return Some((end, vec![(kind, input[pos..end].to_owned())]));
    }
    None
}

/// Tokenizes `input` with PostgreSQL's default parser token types.
///
/// Consecutive blank/punctuation characters are emitted as one `blank` token
/// with token type 12.
pub fn default_parser_tokens(input: &str) -> Vec<(i32, String)> {
    let mut tokens = Vec::new();
    let mut pos = 0;
    while pos < input.len() {
        if let Some((next, produced)) = scan_recognized(input, pos) {
            tokens.extend(produced);
            pos = next;
            continue;
        }
        let start = pos;
        let mut cursor = pos + char_len_at(input, pos).max(1);
        while cursor < input.len() {
            let next = char_at(input, cursor).unwrap_or('\0');
            if matches!(next, '<' | '&') || scan_recognized(input, cursor).is_some() {
                break;
            }
            cursor += char_len_at(input, cursor).max(1);
        }
        tokens.push((12, input[start..cursor].to_owned()));
        pos = cursor;
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_parser_emits_expected_token_types() {
        let tokens = default_parser_tokens("The fat cat 42 3.14 user@example.com");
        assert_eq!(
            tokens,
            vec![
                (1, "The".to_owned()),
                (12, " ".to_owned()),
                (1, "fat".to_owned()),
                (12, " ".to_owned()),
                (1, "cat".to_owned()),
                (12, " ".to_owned()),
                (22, "42".to_owned()),
                (12, " ".to_owned()),
                (20, "3.14".to_owned()),
                (12, " ".to_owned()),
                (4, "user@example.com".to_owned()),
            ]
        );
    }

    #[test]
    fn default_parser_matches_postgres_token_categories() {
        let tokens = default_parser_tokens(
            "345 qwe@efd.r http://example.com/a?b=c qwe-wer ewr1 <b>x</b> &amp;",
        );
        assert_eq!(
            tokens,
            vec![
                (22, "345".to_owned()),
                (12, " ".to_owned()),
                (1, "qwe".to_owned()),
                (12, "@".to_owned()),
                (19, "efd.r".to_owned()),
                (12, " ".to_owned()),
                (14, "http://".to_owned()),
                (5, "example.com/a?b=c".to_owned()),
                (6, "example.com".to_owned()),
                (18, "/a?b=c".to_owned()),
                (12, " ".to_owned()),
                (16, "qwe-wer".to_owned()),
                (11, "qwe".to_owned()),
                (12, "-".to_owned()),
                (11, "wer".to_owned()),
                (12, " ".to_owned()),
                (3, "ewr1".to_owned()),
                (12, " ".to_owned()),
                (13, "<b>".to_owned()),
                (1, "x".to_owned()),
                (13, "</b>".to_owned()),
                (12, " ".to_owned()),
                (23, "&amp;".to_owned()),
            ]
        );
        let tokens = default_parser_tokens("sdjk<we <i <b>");
        assert_eq!(
            tokens,
            vec![
                (1, "sdjk".to_owned()),
                (12, "<".to_owned()),
                (1, "we".to_owned()),
                (12, " ".to_owned()),
                (12, "<".to_owned()),
                (1, "i".to_owned()),
                (12, " ".to_owned()),
                (13, "<b>".to_owned()),
            ]
        );
    }

    #[test]
    fn english_stemmer_handles_common_words() {
        assert_eq!(stem_english("stars"), "star");
        assert_eq!(stem_english("identity"), "ident");
        assert_eq!(stem_english("skies"), "sky");
        assert_eq!(stem_english("title"), "titl");
        assert_eq!(stem_english("readline"), "readlin");
        assert_eq!(stem_english("qwerty"), "qwerti");
    }
}
