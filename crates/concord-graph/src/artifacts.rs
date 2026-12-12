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

/// Gradle (Kotlin or Groovy DSL): `implementation("g:a:v")`, `api 'g:a:v'`,
/// `id("plugin") version "v"`.
fn gradle(text: &str) -> Vec<Symbol> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let config: String = line
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        if config.is_empty() || line.starts_with("//") {
            continue;
        }
        let Some((value, after)) = quoted(&line[config.len()..]) else {
            continue;
        };
        if config == "id" {
            let version = after
                .split_once("version")
                .and_then(|(_, v)| quoted(v))
                .map_or("", |(v, _)| v);
            out.push(dependency(
                "gradle",
                &format!("plugin:{value}"),
                &[version],
                i + 1,
            ));
            continue;
        }
        let parts: Vec<&str> = value.split(':').collect();
        let plausible = (2..=4).contains(&parts.len())
            && !value.contains(char::is_whitespace)
            && !value.contains('/');
        if plausible && !parts[0].is_empty() && !parts[1].is_empty() {
            let version = parts.get(2).copied().unwrap_or("");
            out.push(dependency(
                "gradle",
                &format!("{}:{}", parts[0], parts[1]),
                &[&config, version],
                i + 1,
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
        1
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
                "gradle:plugin:org.springframework.boot",
                "gradle:org.springframework.boot:spring-boot-starter-web",
                "gradle:com.fasterxml.jackson.core:jackson-databind",
                "gradle:org.junit.jupiter:junit-jupiter",
            ]
        );
        let bumped = gradle(&text.replace("2.17.0", "2.18.0"));
        assert_ne!(s[2].contract_hash, bumped[2].contract_hash);
        assert_eq!(s[1].contract_hash, bumped[1].contract_hash);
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
