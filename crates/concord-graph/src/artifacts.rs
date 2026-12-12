use crate::facts::{
    FileContext, FileFacts, LanguageAdapter, LanguageId, RawRef, SourceFile, Symbol, hash,
};
use crate::index::SymbolIndex;
use concord_core::{Edge, SymbolKind};

/// Build files as symbols: every Gradle or Maven dependency becomes
/// `gradle:<group>:<artifact>` or `maven:<group>:<artifact>`, with its version
/// in the contract hash. Two agents adding the same library then meet on the
/// same symbol.
pub struct ArtifactsAdapter;

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn dependency(prefix: &str, group_artifact: &str, detail: &[&str], line: usize) -> Symbol {
    Symbol {
        key: format!("{prefix}:{group_artifact}"),
        kind: SymbolKind::Dependency,
        fqn: group_artifact.to_string(),
        name: group_artifact
            .rsplit(':')
            .next()
            .unwrap_or(group_artifact)
            .to_string(),
        container: None,
        contract_hash: hash(detail),
        body_hash: String::new(),
        arity: None,
        is_test: false,
        line,
    }
}

/// First quoted string in `s` and the text after it.
fn quoted(s: &str) -> Option<(&str, &str)> {
    let start = s.find(['"', '\''])?;
    let quote = s[start..].chars().next()?;
    let rest = &s[start + 1..];
    let end = rest.find(quote)?;
    Some((&rest[..end], &rest[end + 1..]))
}

/// Every quoted string in `s`, each with the text that precedes it.
fn all_quoted(mut s: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    while let Some(start) = s.find(['"', '\'']) {
        let before = &s[..start];
        let Some((value, after)) = quoted(&s[start..]) else {
            break;
        };
        out.push((before, value));
        s = after;
    }
    out
}

/// One part of a coordinate: a group, an artifact or a classifier.
fn coordinate_part(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `group:artifact[:version[:classifier]]`. The version may be empty, a
/// number, a range or a `$variable`, but holds no space or slash.
fn coordinate(value: &str) -> Option<(String, &str)> {
    let parts: Vec<&str> = value.split(':').collect();
    let ok = (2..=4).contains(&parts.len())
        && coordinate_part(parts[0])
        && coordinate_part(parts[1])
        && parts.get(2).is_none_or(|v| !v.contains([' ', '\t', '/']))
        && parts.get(3).is_none_or(|c| coordinate_part(c));
    ok.then(|| {
        (
            format!("{}:{}", parts[0], parts[1]),
            parts.get(2).copied().unwrap_or(""),
        )
    })
}

/// A version catalog accessor after `prefix`: `libs.spring.web` in
/// `implementation(libs.spring.web)`.
fn catalog_alias(s: &str) -> Option<&str> {
    let start = s.find("libs.")?;
    if s[..start]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        return None;
    }
    let alias = &s[start..];
    let end = alias
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_'))
        .unwrap_or(alias.len());
    let alias = alias[..end].trim_end_matches('.');
    (alias.len() > "libs.".len()).then_some(alias)
}

/// Gradle (Kotlin or Groovy DSL). Recognised on a line that starts with a
/// configuration or plugin call:
///
/// - `implementation("g:a:v")`, `api 'g:a:v'`, and every further coordinate
///   on the line, also inside `platform(...)` and `enforcedPlatform(...)`;
/// - `id("plugin") version "v"` and `kotlin("jvm") version "v"`;
/// - `implementation(kotlin("stdlib"))`, the Kotlin shorthand for
///   `org.jetbrains.kotlin:kotlin-stdlib`;
/// - `implementation(libs.some.alias)` and `alias(libs.plugins.x)`, keyed by
///   the version catalog alias (`gradle:catalog:libs.some.alias`).
///
/// The same library declared once by coordinate and once through a catalog
/// alias gives two symbols: resolving the alias needs the catalog file.
fn gradle(text: &str) -> Vec<Symbol> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let (line, n) = (raw.trim(), i + 1);
        let config: String = line
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        if config.is_empty() || line.starts_with("//") {
            continue;
        }
        let rest = &line[config.len()..];
        let strings = all_quoted(rest);
        let version_after = |marker: &str| {
            rest.split_once(marker)
                .and_then(|(_, v)| quoted(v))
                .map_or("", |(v, _)| v)
        };
        match (config.as_str(), strings.first()) {
            ("id", Some((_, value))) => {
                let key = format!("plugin:{value}");
                out.push(dependency("gradle", &key, &[version_after("version")], n));
                continue;
            }
            ("kotlin", Some((_, value))) if coordinate_part(value) => {
                let key = format!("plugin:org.jetbrains.kotlin.{value}");
                out.push(dependency("gradle", &key, &[version_after("version")], n));
                continue;
            }
            _ => {}
        }
        for (before, value) in &strings {
            if before.trim_end().ends_with("kotlin(") && coordinate_part(value) {
                let key = format!("org.jetbrains.kotlin:kotlin-{value}");
                out.push(dependency("gradle", &key, &[&config, ""], n));
            } else if let Some((key, version)) = coordinate(value) {
                out.push(dependency("gradle", &key, &[&config, version], n));
            }
        }
        if let Some(alias) = catalog_alias(rest) {
            out.push(dependency(
                "gradle",
                &format!("catalog:{alias}"),
                &[&config],
                n,
            ));
        }
    }
    out
}

/// Text of the first `<tag>...</tag>` in `block`.
fn xml_tag<'a>(block: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let start = block.find(&open)? + open.len();
    let end = block[start..].find(&format!("</{tag}>"))?;
    Some(block[start..start + end].trim())
}

/// Maven: every `<dependency>` and `<plugin>` block of a POM.
fn maven(text: &str) -> Vec<Symbol> {
    let mut out = Vec::new();
    for tag in ["dependency", "plugin"] {
        let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
        let mut offset = 0;
        while let Some(start) = text[offset..].find(&open) {
            let start = offset + start;
            let Some(len) = text[start..].find(&close) else {
                break;
            };
            let block = &text[start..start + len];
            offset = start + len;
            let (Some(group), Some(artifact)) =
                (xml_tag(block, "groupId"), xml_tag(block, "artifactId"))
            else {
                continue;
            };
            let version = xml_tag(block, "version").unwrap_or("");
            let scope = xml_tag(block, "scope").unwrap_or("");
            let line = text[..start].matches('\n').count() + 1;
            out.push(dependency(
                "maven",
                &format!("{group}:{artifact}"),
                &[tag, version, scope],
                line,
            ));
        }
    }
    out.sort_by_key(|s| s.line);
    out
}

impl LanguageAdapter for ArtifactsAdapter {
    fn language(&self) -> LanguageId {
        LanguageId("artifacts")
    }

    fn version(&self) -> u32 {
        // 2: several coordinates per line, Kotlin shorthands, catalog aliases.
        2
    }

    fn handles(&self, path: &str) -> bool {
        matches!(
            file_name(path),
            "build.gradle.kts"
                | "build.gradle"
                | "settings.gradle.kts"
                | "settings.gradle"
                | "pom.xml"
        )
    }

    fn extract(&self, file: &SourceFile) -> FileFacts {
        // Decided by content, not by path: facts are cached by blob id.
        let symbols = if file.text.trim_start().starts_with('<') {
            maven(file.text)
        } else {
            gradle(file.text)
        };
        FileFacts {
            symbols,
            ..Default::default()
        }
    }

    fn resolve(&self, _ctx: &FileContext, _refs: &[RawRef], _index: &SymbolIndex) -> Vec<Edge> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(symbols: &[Symbol]) -> Vec<&str> {
        symbols.iter().map(|s| s.key.as_str()).collect()
    }

    #[test]
    fn gradle_dependencies_and_plugins() {
        let text = r#"
plugins {
    kotlin("jvm") version "2.0.0"
    id("org.springframework.boot") version "3.3.0"
}
dependencies {
    implementation("org.springframework.boot:spring-boot-starter-web")
    implementation("com.fasterxml.jackson.core:jackson-databind:2.17.0")
    testImplementation 'org.junit.jupiter:junit-jupiter:5.10.0'
    // implementation("commented:out:1")
    implementation(project(":core"))
}
"#;
        let s = gradle(text);
        assert_eq!(
            keys(&s),
            [
                "gradle:plugin:org.jetbrains.kotlin.jvm",
                "gradle:plugin:org.springframework.boot",
                "gradle:org.springframework.boot:spring-boot-starter-web",
                "gradle:com.fasterxml.jackson.core:jackson-databind",
                "gradle:org.junit.jupiter:junit-jupiter",
            ]
        );
        let bumped = gradle(&text.replace("2.17.0", "2.18.0"));
        assert_ne!(s[3].contract_hash, bumped[3].contract_hash);
        assert_eq!(s[2].contract_hash, bumped[2].contract_hash);
    }

    #[test]
    fn gradle_declaration_styles() {
        let text = r#"
plugins {
    kotlin("jvm") version "2.0.0"
    alias(libs.plugins.spring.boot)
}
dependencies {
    implementation(platform("org.springframework.boot:spring-boot-dependencies:3.3.0"))
    implementation("a.b:first:1") { exclude("c.d:second") }
    implementation(kotlin("stdlib"))
    implementation(libs.jackson.databind)
    runtimeOnly("org.x:native:1.0:linux")
    implementation("too:many:parts:in:here")
    implementation("not a coordinate: at all")
    implementation("http://example.com:8080/x")
    val mylibs.thing = 1
}
"#;
        let s = gradle(text);
        assert_eq!(
            keys(&s),
            [
                "gradle:plugin:org.jetbrains.kotlin.jvm",
                "gradle:catalog:libs.plugins.spring.boot",
                "gradle:org.springframework.boot:spring-boot-dependencies",
                "gradle:a.b:first",
                "gradle:c.d:second",
                "gradle:org.jetbrains.kotlin:kotlin-stdlib",
                "gradle:catalog:libs.jackson.databind",
                "gradle:org.x:native",
            ]
        );
        // The plugin version is part of its contract.
        let bumped = gradle(&text.replace("2.0.0", "2.1.0"));
        assert_ne!(s[0].contract_hash, bumped[0].contract_hash);
    }

    #[test]
    fn maven_dependencies() {
        let text = "<project>\n<dependencies>\n<dependency>\n<groupId>org.x</groupId>\n<artifactId>lib</artifactId>\n<version>1.0</version>\n</dependency>\n<dependency><groupId>org.y</groupId><artifactId>t</artifactId><scope>test</scope></dependency>\n</dependencies>\n</project>";
        let s = maven(text);
        assert_eq!(keys(&s), ["maven:org.x:lib", "maven:org.y:t"]);
        assert_eq!(s[0].line, 3);
        assert_ne!(
            s[0].contract_hash,
            maven(&text.replace("1.0", "1.1"))[0].contract_hash
        );
    }
}
