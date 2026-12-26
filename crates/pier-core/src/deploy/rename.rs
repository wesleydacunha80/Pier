//! A service's compose file under another name.
//!
//! The name is in two places Docker cares about. The container's, which is
//! written in the file. And the volumes', which is not: Compose calls a volume
//! `<project>_<key>`, and the project is the stack. Brought up under another
//! name, the same file gets new, empty volumes and the data stays behind in the
//! old ones. So a rename writes the names the volumes have now into the file.
//!
//! The file does not stay as the rename left it: a catalog service's is made
//! again from the catalog when its environment changes. So the service also
//! remembers the project its volumes are of, and every start writes the names
//! in again.

use crate::state::AppState;

/// The compose file of `old_stack` as `new_stack` runs it: its containers by
/// the new name, its volumes the ones it has in `project`. `Err` names a volume
/// that is written in a way this cannot give a name to.
pub(crate) fn compose(
    yaml: &str,
    project: &str,
    old_stack: &str,
    new_stack: &str,
) -> Result<String, String> {
    let pinned = pin_volumes(yaml, project)?;
    Ok(pinned.replace(
        &format!("container_name: {old_stack}"),
        &format!("container_name: {new_stack}"),
    ))
}

/// The project a renamed service keeps its volumes from: the one of the name
/// it had before its first rename. `None` for a service never renamed.
pub(crate) fn kept_project_in(db: &rusqlite::Connection, service_id: &str) -> Option<String> {
    db.query_row(
        "SELECT volume_project FROM services WHERE id = ?1",
        [service_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .filter(|project| !project.is_empty())
}

/// `yaml` as the service is started: with the volumes it kept through a rename.
pub(crate) fn kept(state: &AppState, service_id: &str, yaml: &str) -> Result<String, String> {
    let project = state
        .db
        .lock()
        .ok()
        .and_then(|db| kept_project_in(&db, service_id));
    match project {
        Some(project) => pin_volumes(yaml, &project),
        None => Ok(yaml.to_string()),
    }
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Blank, or a comment.
fn says_nothing(line: &str) -> bool {
    let text = line.trim();
    text.is_empty() || text.starts_with('#')
}

/// What follows the colon, without a comment.
fn value_of(after_colon: &str) -> &str {
    let value = after_colon.trim();
    if value.starts_with('#') {
        return "";
    }
    value.split(" #").next().unwrap_or("").trim()
}

/// Give every volume of the top-level `volumes:` the name it has in `project`,
/// unless it says its own or is an external one.
fn pin_volumes(yaml: &str, project: &str) -> Result<String, String> {
    let lines: Vec<&str> = yaml.lines().collect();
    let Some(start) = lines.iter().position(|line| line.starts_with("volumes:")) else {
        return Ok(yaml.to_string());
    };
    match value_of(&lines[start]["volumes:".len()..]) {
        "" => {}
        "{}" | "null" | "~" => return Ok(yaml.to_string()),
        _ => return Err("volumes".into()),
    }
    let end = lines[start + 1..]
        .iter()
        .position(|line| !says_nothing(line) && indent_of(line) == 0)
        .map_or(lines.len(), |offset| start + 1 + offset);
    let Some(entry_indent) = lines[start + 1..end]
        .iter()
        .find(|line| !says_nothing(line))
        .map(|line| indent_of(line))
    else {
        return Ok(yaml.to_string());
    };

    let mut out: Vec<String> = lines[..=start].iter().map(|l| l.to_string()).collect();
    let mut at = start + 1;
    while at < end {
        let line = lines[at];
        at += 1;
        if says_nothing(line) || indent_of(line) != entry_indent {
            out.push(line.to_string());
            continue;
        }
        let Some(colon) = line.find(':') else {
            return Err(line.trim().to_string());
        };
        let key = line[..colon].trim().trim_matches(['"', '\'']);
        let named = format!("name: {project}_{key}");
        let children: Vec<&str> = lines[at..end]
            .iter()
            .take_while(|l| says_nothing(l) || indent_of(l) > entry_indent)
            .copied()
            .collect();
        let settings: Vec<&str> = children
            .iter()
            .filter(|l| !says_nothing(l))
            .copied()
            .collect();
        let own_name = settings.iter().any(|l| {
            let setting = l.trim();
            setting.starts_with("name:")
                || (setting.starts_with("external:")
                    && value_of(&setting["external:".len()..]) != "false")
        });
        match value_of(&line[colon + 1..]) {
            "" | "{}" | "null" | "~" => {}
            // `data: {driver: local}` and the like.
            written if written.contains("name:") || written.contains("external:") => {
                out.push(line.to_string());
                continue;
            }
            _ => return Err(key.to_string()),
        }
        out.push(line[..=colon].to_string());
        if !own_name {
            let child_indent = settings.first().map_or(entry_indent + 2, |l| indent_of(l));
            out.push(format!("{}{named}", " ".repeat(child_indent)));
        }
        out.extend(children.iter().map(|l| l.to_string()));
        at += children.len();
    }
    out.extend(lines[end..].iter().map(|l| l.to_string()));

    let mut pinned = out.join("\n");
    if yaml.ends_with('\n') {
        pinned.push('\n');
    }
    Ok(pinned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::stack_copy::project_of;

    const CATALOG: &str = "services:\n  vault:\n    image: vaultwarden/server:1.38.0\n    container_name: pier-vault\n    volumes:\n      - data:/data\n    networks:\n      - pier-net\nvolumes:\n  data:\nnetworks:\n  pier-net:\n    external: true\n";

    #[test]
    fn a_renamed_service_keeps_its_volume() {
        let renamed = compose(CATALOG, "pier-vault", "pier-vault", "pier-senhas").unwrap();
        assert!(renamed.contains("    container_name: pier-senhas\n"));
        assert!(renamed.contains("volumes:\n  data:\n    name: pier-vault_data\nnetworks:\n"));
        // The mount in the service is not a volume's definition.
        assert!(renamed.contains("    volumes:\n      - data:/data\n"));
        assert!(renamed.ends_with("    external: true\n"));
    }

    #[test]
    fn a_second_rename_keeps_the_first_volume() {
        let once = compose(CATALOG, "pier-vault", "pier-vault", "pier-senhas").unwrap();
        let twice = compose(&once, "pier-vault", "pier-senhas", "pier-cofre").unwrap();
        assert!(twice.contains("    container_name: pier-cofre\n"));
        assert!(twice.contains("  data:\n    name: pier-vault_data\n"));
        assert!(!twice.contains("pier-senhas"));
    }

    #[test]
    fn a_file_made_again_from_the_catalog_keeps_the_first_volume() {
        // What an environment change stores for the renamed service.
        let made_again = CATALOG.replace("pier-vault", "pier-senhas");
        let twice = compose(&made_again, "pier-vault", "pier-senhas", "pier-cofre").unwrap();
        assert!(twice.contains("  data:\n    name: pier-vault_data\n"));
        // And what every start makes of it.
        let started = pin_volumes(&made_again, "pier-vault").unwrap();
        assert!(started.contains("  data:\n    name: pier-vault_data\n"));
        assert_eq!(pin_volumes(&started, "pier-vault").unwrap(), started);
    }

    #[test]
    fn only_a_renamed_service_has_a_project_to_keep() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE services (id TEXT, volume_project TEXT);
             INSERT INTO services VALUES ('renamed', 'pier-vault'), ('new', NULL), ('blank', '');",
        )
        .unwrap();
        let kept = kept_project_in(&db, "renamed");
        assert_eq!(kept.as_deref(), Some("pier-vault"));
        for never in ["new", "blank", "missing"] {
            assert_eq!(kept_project_in(&db, never), None, "{never}");
        }
    }

    #[test]
    fn every_container_of_a_stack_is_renamed() {
        let yaml = "services:\n  a:\n    container_name: pier-db-node-1\n  b:\n    container_name: pier-db-node-2\n";
        let renamed = compose(yaml, "pier-db", "pier-db", "pier-main").unwrap();
        assert!(renamed.contains("container_name: pier-main-node-1"));
        assert!(renamed.contains("container_name: pier-main-node-2"));
    }

    #[test]
    fn volumes_with_settings_get_a_name_next_to_them() {
        let yaml = "services: {}\nvolumes:\n    # the database\n    db:\n        driver: local\n    cache: {}\n    files:\n";
        let pinned = pin_volumes(yaml, "pier-app").unwrap();
        assert_eq!(
            pinned,
            "services: {}\nvolumes:\n    # the database\n    db:\n        name: pier-app_db\n        driver: local\n    cache:\n      name: pier-app_cache\n    files:\n      name: pier-app_files\n"
        );
    }

    #[test]
    fn named_and_external_volumes_are_left_alone() {
        let yaml = "volumes:\n  a:\n    name: shared\n  b:\n    external: true\n  c: {name: mine}\n  d:\n    external: false\n";
        let pinned = pin_volumes(yaml, "pier-app").unwrap();
        assert_eq!(
            pinned,
            "volumes:\n  a:\n    name: shared\n  b:\n    external: true\n  c: {name: mine}\n  d:\n    name: pier-app_d\n    external: false\n"
        );
    }

    #[test]
    fn a_file_without_volumes_is_unchanged() {
        let yaml = "services:\n  web:\n    image: nginx\n    volumes:\n      - ./html:/usr/share/nginx/html\n";
        assert_eq!(pin_volumes(yaml, "pier-web").unwrap(), yaml);
        assert_eq!(
            pin_volumes("volumes: {}\n", "pier-web").unwrap(),
            "volumes: {}\n"
        );
    }

    #[test]
    fn a_volume_it_cannot_name_stops_the_rename() {
        let yaml = "volumes:\n  data: {driver: local}\n";
        assert_eq!(pin_volumes(yaml, "pier-app"), Err("data".to_string()));
    }

    #[test]
    fn the_project_is_the_one_compose_makes_of_the_stack() {
        let yaml = "volumes:\n  data:\n";
        let project = project_of("pier-My.App");
        let renamed = compose(yaml, &project, "pier-My.App", "pier-x").unwrap();
        assert!(renamed.contains("name: pier-myapp_data"));
    }
}
