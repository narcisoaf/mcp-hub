//! The hub's own skill: how to set up and look after mcp-hub, with its README for reference.
//! Served next to the skills of its servers, from the binary itself.

use std::sync::LazyLock;

use rmcp::model::{ResourceContents, Skill, SkillFrontmatter, SkillResource, SkillResources};

/// The URIs of the skill's files start with this.
pub const ROOT: &str = "skill://mcp-hub/";

/// The skill's files, by name under [`ROOT`]: `SKILL.md` first.
const FILES: [(&str, &str); 2] = [
    ("SKILL.md", include_str!("../skills/mcp-hub/SKILL.md")),
    ("README.md", include_str!("../README.md")),
];

static SKILL: LazyLock<Skill> = LazyLock::new(|| {
    let (name, description) = frontmatter(FILES[0].1);
    let files = FILES
        .iter()
        .map(|(file, text)| SkillResource::from_bytes(format!("{ROOT}{file}"), text.as_bytes()));
    Skill::new(
        format!("{ROOT}SKILL.md"),
        SkillFrontmatter::new(name, description),
        SkillResources::Files(files.collect()),
    )
});

/// The skill, as `skills/list` and `skills/get` give it.
pub fn skill() -> Skill {
    SKILL.clone()
}

/// The file of the skill at `uri`, if there is one.
pub fn read(uri: &str) -> Option<ResourceContents> {
    let file = uri.strip_prefix(ROOT)?;
    let (_, text) = FILES.iter().find(|(name, _)| *name == file)?;
    Some(ResourceContents::text(*text, uri).with_mime_type("text/markdown"))
}

/// The `name` and `description` in the frontmatter of a `SKILL.md`, each on a line of its own.
fn frontmatter(text: &str) -> (&str, &str) {
    let block = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"));
    let lines = block.map(|(block, _)| block.lines()).into_iter().flatten();
    let (mut name, mut description) = ("", "");
    for line in lines {
        if let Some(value) = line.strip_prefix("name: ") {
            name = value.trim();
        } else if let Some(value) = line.strip_prefix("description: ") {
            description = value.trim();
        }
    }
    (name, description)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_a_valid_skill() {
        let skill = skill();
        skill.validate().unwrap();
        assert_eq!(skill.name(), "mcp-hub");
        assert!(skill.frontmatter.description.len() > 100);
        let SkillResources::Files(files) = &skill.resources else {
            panic!("no files");
        };
        for file in files {
            let Some(ResourceContents::TextResourceContents { text, .. }) = read(&file.uri) else {
                panic!("cannot read {}", file.uri);
            };
            file.verify(text.as_bytes()).unwrap();
        }
        assert!(read("skill://mcp-hub/other.md").is_none());
        assert!(read("skill://other/SKILL.md").is_none());
    }
}
