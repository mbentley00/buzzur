//! Roster loading from QBJ files — the JSON registration/tournament format
//! that MODAQ and the other quizbowl scoring tools import and export.
//!
//! Parsing is deliberately forgiving, the same way MODAQ's importer is: a file
//! may be a bare array of registrations, a tournament object holding them, or a
//! serialized bundle whose `objects` list contains the tournament. In a bundle,
//! an entry may be written in place or be a `{"$ref": id}` pointing to another
//! object, which is how some YellowFruit files list teams and players. Entries that
//! are malformed or have no players are skipped rather than failing the whole
//! file; only a file with nothing usable in it is an error.

use std::collections::HashMap;
use std::path::Path;

use serde_json::Value;

/// One team and its players, in the order the file lists them.
#[derive(Clone, Debug, PartialEq)]
pub struct Team {
    pub name: String,
    pub players: Vec<String>,
}

pub struct Roster {
    /// Tournament name, when the file carries one.
    pub name: Option<String>,
    pub teams: Vec<Team>,
}

impl Roster {
    pub fn load(path: &Path) -> Result<Roster, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("Can't read {}: {e}", path.display()))?;
        // Some Windows programs put a byte order mark first.
        Roster::parse(text.trim_start_matches('\u{feff}'))
    }

    pub fn parse(text: &str) -> Result<Roster, String> {
        let root: Value = serde_json::from_str(text).map_err(|e| format!("Not valid JSON: {e}"))?;
        let (name, registrations) =
            find_registrations(&root).ok_or("No list of registrations found in the file.")?;

        let mut ids = HashMap::new();
        collect_ids(&root, &mut ids);
        let mut teams = Vec::new();
        for reg in registrations {
            let reg = resolve(reg, &ids);
            let Some(list) = reg.get("teams").and_then(Value::as_array) else {
                continue;
            };
            for team in list {
                let team = resolve(team, &ids);
                let Some(name) = string_field(team, "name") else {
                    continue;
                };
                let players: Vec<String> = team
                    .get("players")
                    .and_then(Value::as_array)
                    .map(|ps| ps.iter().filter_map(|p| string_field(resolve(p, &ids), "name")).collect())
                    .unwrap_or_default();
                // A registration with no players listed can't be seated.
                if players.is_empty() {
                    continue;
                }
                teams.push(Team { name, players });
            }
        }

        if teams.is_empty() {
            return Err("No teams with players found in the file.".to_owned());
        }
        Ok(Roster { name, teams })
    }

    /// Index of the team whose name matches, ignoring case and surrounding
    /// space — for matching names typed on the command line.
    pub fn find_team(&self, name: &str) -> Option<usize> {
        let want = name.trim().to_lowercase();
        self.teams.iter().position(|t| t.name.to_lowercase() == want)
    }

    pub fn player(&self, team: usize, player: usize) -> Option<&str> {
        self.teams
            .get(team)?
            .players
            .get(player)
            .map(String::as_str)
    }
}

/// Locates the registration list in any of the three shapes these files come
/// in, along with the tournament name if one is present.
fn find_registrations(root: &Value) -> Option<(Option<String>, &Vec<Value>)> {
    // A bare array of registrations.
    if let Some(list) = root.as_array() {
        return Some((None, list));
    }
    // A tournament object: {"name": ..., "registrations": [...]}
    if let Some(list) = root.get("registrations").and_then(Value::as_array) {
        return Some((string_field(root, "name"), list));
    }
    // A serialized bundle: {"version": ..., "objects": [{"type": "Tournament", ...}]}
    root.get("objects")?.as_array()?.iter().find_map(|object| {
        let list = object.get("registrations")?.as_array()?;
        Some((string_field(object, "name"), list))
    })
}

/// Every object in the file that has an `id`, wherever it's written.
fn collect_ids<'a>(value: &'a Value, ids: &mut HashMap<&'a str, &'a Value>) {
    match value {
        Value::Array(list) => list.iter().for_each(|v| collect_ids(v, ids)),
        Value::Object(fields) => {
            if let Some(id) = value.get("id").and_then(Value::as_str) {
                ids.insert(id, value);
            }
            fields.values().for_each(|v| collect_ids(v, ids));
        }
        _ => {}
    }
}

/// The object a `$ref` points to, or the value itself when it isn't one.
fn resolve<'a>(value: &'a Value, ids: &HashMap<&str, &'a Value>) -> &'a Value {
    value
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|id| ids.get(id).copied())
        .unwrap_or(value)
}

/// A non-empty, trimmed string field, or None when it's missing or blank.
fn string_field(value: &Value, key: &str) -> Option<String> {
    let text = value.get(key)?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// What to call each seated player out loud: their first name where that is
/// unique among everyone seated, otherwise their full name. Two seats holding
/// the same player aren't a conflict — only two different people who share a
/// first name are.
///
/// `seated` is indexed by seat, with None for empty seats; the result lines up
/// with it one for one.
pub fn speech_names(seated: &[Option<String>]) -> Vec<Option<String>> {
    let mut variants: HashMap<String, Vec<&str>> = HashMap::new();
    for full in seated.iter().flatten() {
        let others = variants.entry(first_name(full).to_lowercase()).or_default();
        if !others.contains(&full.as_str()) {
            others.push(full);
        }
    }
    seated
        .iter()
        .map(|full| {
            let full = full.as_ref()?;
            let shared = variants
                .get(&first_name(full).to_lowercase())
                .is_some_and(|v| v.len() > 1);
            Some(if shared {
                full.clone()
            } else {
                first_name(full).to_owned()
            })
        })
        .collect()
}

fn first_name(full: &str) -> &str {
    full.split_whitespace().next().unwrap_or(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUNDLE: &str = r#"{"version":"2.1.1","objects":[{"name":"2026 PACE NSC",
        "registrations":[
          {"name":"Belmont","teams":[
            {"name":"Belmont A","players":[{"name":"Andrew Gao"},{"name":"Peter Mahowald"}]},
            {"name":"Belmont B","players":[{"name":"Ulises Shah"}]}]},
          {"name":"Hazen","teams":[{"name":"Hazen","players":[{"name":"Padraig Finan"}]}]}
        ],"type":"Tournament"}]}"#;

    #[test]
    fn reads_a_serialized_tournament_bundle() {
        let roster = Roster::parse(BUNDLE).unwrap();
        assert_eq!(roster.name.as_deref(), Some("2026 PACE NSC"));
        let names: Vec<&str> = roster.teams.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Belmont A", "Belmont B", "Hazen"]);
        assert_eq!(roster.teams[0].players, ["Andrew Gao", "Peter Mahowald"]);
    }

    #[test]
    fn follows_references_to_teams_and_players() {
        let json = r#"{"version":"2.1.1","objects":[
            {"type":"Tournament","name":"T","registrations":[
              {"name":"Lions","teams":[{"$ref":"Team_Lions"}]},
              {"$ref":"Registration_Bears"},
              {"name":"Gone","teams":[{"$ref":"Team_Missing"}]}]},
            {"type":"Registration","id":"Registration_Bears","teams":[
              {"name":"Bears","players":[{"name":"Bo Ray","id":"Player_Bo"}]}]},
            {"type":"Team","id":"Team_Lions","name":"Lions",
              "players":[{"$ref":"Player_Ann"},{"$ref":"Player_Cy"}]},
            {"type":"Player","id":"Player_Ann","name":"Ann Lee"},
            {"type":"Player","id":"Player_Cy","name":"Cy Moe"}]}"#;
        let roster = Roster::parse(json).unwrap();
        let teams: Vec<_> = roster.teams.iter().map(|t| (t.name.as_str(), t.players.clone())).collect();
        assert_eq!(teams, [
            ("Lions", vec!["Ann Lee".to_owned(), "Cy Moe".to_owned()]),
            ("Bears", vec!["Bo Ray".to_owned()]),
        ]);
    }

    #[test]
    fn reads_a_bare_tournament_object() {
        let json = r#"{"name":"T","registrations":[{"teams":[
            {"name":"A","players":[{"name":"Ann Lee"}]}]}]}"#;
        let roster = Roster::parse(json).unwrap();
        assert_eq!(roster.name.as_deref(), Some("T"));
        assert_eq!(roster.teams[0].players, ["Ann Lee"]);
    }

    #[test]
    fn reads_a_bare_registration_array() {
        let json = r#"[{"teams":[{"name":"A","players":[{"name":"Ann Lee"}]}]}]"#;
        let roster = Roster::parse(json).unwrap();
        assert_eq!(roster.name, None);
        assert_eq!(roster.teams.len(), 1);
    }

    #[test]
    fn skips_unusable_entries_but_keeps_the_rest() {
        let json = r#"[{"teams":[
            {"name":"Empty","players":[]},
            {"players":[{"name":"No Team Name"}]},
            {"name":"Good","players":[{"name":"Ann Lee"},{"nickname":"skipped"}]}]}]"#;
        let roster = Roster::parse(json).unwrap();
        assert_eq!(roster.teams.len(), 1);
        assert_eq!(roster.teams[0].name, "Good");
        assert_eq!(roster.teams[0].players, ["Ann Lee"]);
    }

    #[test]
    fn rejects_files_with_nothing_usable() {
        assert!(Roster::parse("not json").is_err());
        assert!(Roster::parse(r#"{"packet":[]}"#).is_err());
        assert!(Roster::parse(r#"[{"teams":[{"name":"A","players":[]}]}]"#).is_err());
    }

    #[test]
    fn finds_teams_by_name_ignoring_case() {
        let roster = Roster::parse(BUNDLE).unwrap();
        assert_eq!(roster.find_team(" belmont b "), Some(1));
        assert_eq!(roster.find_team("Belmont C"), None);
    }

    fn seated(names: &[&str]) -> Vec<Option<String>> {
        names
            .iter()
            .map(|n| (!n.is_empty()).then(|| (*n).to_owned()))
            .collect()
    }

    #[test]
    fn uses_first_names_when_they_are_unique() {
        let out = speech_names(&seated(&["Andrew Gao", "", "Peter Mahowald"]));
        assert_eq!(out, seated(&["Andrew", "", "Peter"]));
    }

    #[test]
    fn falls_back_to_full_names_where_first_names_collide() {
        let out = speech_names(&seated(&["Ethan Chen", "Ethan Koay", "Peter Mahowald"]));
        assert_eq!(out, seated(&["Ethan Chen", "Ethan Koay", "Peter"]));
    }

    #[test]
    fn one_player_in_two_seats_is_not_a_collision() {
        let out = speech_names(&seated(&["Ethan Chen", "Ethan Chen"]));
        assert_eq!(out, seated(&["Ethan", "Ethan"]));
    }

    #[test]
    fn one_word_and_mixed_case_names_still_work() {
        let out = speech_names(&seated(&["Prince", "prince Ali"]));
        assert_eq!(out, seated(&["Prince", "prince Ali"]));
    }
}
