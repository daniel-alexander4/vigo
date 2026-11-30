// Copyright (c) 2026 Alexander4, LLC
// SPDX-License-Identifier: Apache-2.0

//! Firewall executor — manages UFW rules idempotently.

use super::{Action, CommandRunner, DefaultRunner, Executor, ResourceResult};
use std::collections::HashMap;
use std::time::Instant;

pub struct FirewallExecutor {
    pub runner: Box<dyn CommandRunner>,
}

impl FirewallExecutor {
    pub fn new() -> Self {
        Self {
            runner: Box::new(DefaultRunner),
        }
    }

    fn rule_exists(&self, port: &str, proto: &str) -> bool {
        let output = match self.runner.run("ufw", &["status", "verbose"]) {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
            _ => return false,
        };

        // An inactive ufw lists no rules in `status`, even ones already added,
        // so every run would re-add them and report a change. Its stored rules
        // are still listed by `ufw show added`, so check those instead.
        if output.lines().next().map(str::trim) == Some("Status: inactive") {
            return match self.runner.run("ufw", &["show", "added"]) {
                Ok(o) if o.status.success() => {
                    added_rule_exists(&String::from_utf8_lossy(&o.stdout), port, proto)
                }
                _ => false,
            };
        }

        let needle = if proto.is_empty() || proto == "any" {
            port.to_string()
        } else {
            format!("{}/{}", port, proto)
        };

        output.lines().any(|line| line.contains(&needle))
    }
}

/// Reports whether `ufw show added` output holds a rule for `port` (and
/// `proto`, unless empty/"any"). ufw prints each rule as the command that adds
/// it, in either short form (`ufw allow 22/tcp`) or full form
/// (`ufw allow from 10.0.0.1 to any port 68 proto udp`). Only tokens before
/// `comment` are read, so a port number inside a comment never matches.
fn added_rule_exists(output: &str, port: &str, proto: &str) -> bool {
    added_rules(output).any(|tokens| rule_targets(&tokens, port, proto))
}

/// Yields each `ufw show added` rule as its tokens, `ufw` first, cut before
/// `comment` so a port number inside a comment is never read.
fn added_rules(output: &str) -> impl Iterator<Item = Vec<&str>> {
    output.lines().filter_map(|line| {
        let tokens: Vec<&str> = line
            .split_whitespace()
            .take_while(|t| *t != "comment")
            .collect();
        (tokens.first() == Some(&"ufw")).then_some(tokens)
    })
}

/// Reports whether a rule's tokens target `port` (and `proto`, unless
/// empty/"any"), in either short or full form.
fn rule_targets(tokens: &[&str], port: &str, proto: &str) -> bool {
    let any_proto = proto.is_empty() || proto == "any";
    let after = |key: &str| tokens.windows(2).find(|w| w[0] == key).map(|w| w[1]);
    if tokens.contains(&"port") {
        // Full form: the port and proto are keyword arguments.
        return after("port") == Some(port) && (any_proto || after("proto") == Some(proto));
    }
    // Short form: `PORT/PROTO`, or a bare `PORT` that covers every proto.
    tokens.iter().any(|t| match t.split_once('/') {
        Some((p, pr)) => p == port && (any_proto || pr == proto),
        None => *t == port,
    })
}

/// The `ufw delete` arguments for every stored rule that `state: absent`
/// must remove: same port and proto, same action (any action when none is
/// given), same direction — whatever its source address. Matching on the
/// stored rule rather than rebuilding it from the resource's params is what
/// lets a rule scoped to a source range (`from 192.168.0.0/16`) be removed;
/// a rebuilt `ufw delete allow 8080/tcp` names a different rule, which ufw
/// reports as non-existent while exiting 0.
fn rules_to_delete(output: &str, action: &str, direction: &str, port: &str, proto: &str) -> Vec<Vec<String>> {
    added_rules(output)
        .filter(|tokens| {
            let rule_action = tokens.get(1).copied().unwrap_or("");
            let rule_direction = if tokens.get(2) == Some(&"out") { "out" } else { "in" };
            (action.is_empty() || rule_action == action)
                && rule_direction == direction
                && rule_targets(tokens, port, proto)
        })
        .map(|tokens| {
            std::iter::once("delete".to_string())
                .chain(tokens[1..].iter().map(|t| t.to_string()))
                .collect()
        })
        .collect()
}

impl Executor for FirewallExecutor {
    fn execute(&self, params: &HashMap<String, String>, dry_run: bool) -> ResourceResult {
        let start = Instant::now();
        let port = params
            .get("port")
            .cloned()
            .unwrap_or_default();

        let mut result = ResourceResult::new("firewall", &port);

        if port.is_empty() {
            result.error = Some("firewall executor: port param is required".into());
            result.duration_ms = start.elapsed().as_millis() as i32;
            return result;
        }

        let state = params.get("state").map(|s| s.as_str()).unwrap_or("present");
        let proto = params.get("proto").map(|s| s.as_str()).unwrap_or("any");
        let action = params.get("action").cloned().unwrap_or_default();
        let from = params.get("from").map(|s| s.as_str()).unwrap_or("any");
        let direction = params.get("direction").map(|s| s.as_str()).unwrap_or("in");
        let comment = params.get("comment").cloned().unwrap_or_default();

        let proto_str = if proto == "any" { "" } else { proto };

        match state {
            "present" => {
                if action.is_empty() {
                    result.error = Some("firewall executor: action param is required for state=present".into());
                    result.duration_ms = start.elapsed().as_millis() as i32;
                    return result;
                }

                if self.rule_exists(&port, proto_str) {
                    result.action = Action::None;
                    result.duration_ms = start.elapsed().as_millis() as i32;
                    return result;
                }

                result.action = Action::Created;
                result.changed = true;

                if dry_run {
                    result.duration_ms = start.elapsed().as_millis() as i32;
                    return result;
                }

                // Build ufw command. Use simple form "ufw allow 22/tcp" for
                // basic inbound rules with no comment; verbose form when
                // source, direction, or comment is specified (comment keyword
                // is only valid in verbose syntax).
                let mut args: Vec<String> = Vec::new();
                let use_verbose = from != "any" || direction != "in" || !comment.is_empty();
                if use_verbose {
                    // UFW full syntax order:
                    //   ufw ACTION [DIRECTION] [proto PROTO] from ADDR to ADDR port PORT [comment COMMENT]
                    args.push(action.clone());
                    if direction != "in" {
                        args.push(direction.into());
                    }
                    if !proto_str.is_empty() {
                        args.extend(["proto".into(), proto_str.into()]);
                    }
                    args.extend(["from".into(), from.into(), "to".into(), "any".into(), "port".into(), port.clone()]);
                    if !comment.is_empty() {
                        args.extend(["comment".into(), comment.clone()]);
                    }
                } else {
                    let port_spec = if !proto_str.is_empty() {
                        format!("{}/{}", port, proto_str)
                    } else {
                        port.clone()
                    };
                    args.push(action.clone());
                    args.push(port_spec);
                }

                let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                match self.runner.run("ufw", &arg_refs) {
                    Ok(o) if !o.status.success() => {
                        let stderr = String::from_utf8_lossy(&o.stderr);
                        result.error = Some(format!("ufw: {}", stderr));
                    }
                    Err(e) => result.error = Some(format!("ufw: {}", e)),
                    _ => {}
                }
            }
            "absent" => {
                // `ufw show added` lists stored rules whether ufw is active or
                // not, as the exact commands that added them.
                let added = match self.runner.run("ufw", &["show", "added"]) {
                    Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
                    Ok(o) => {
                        result.error = Some(format!("ufw show added: {}", String::from_utf8_lossy(&o.stderr)));
                        result.duration_ms = start.elapsed().as_millis() as i32;
                        return result;
                    }
                    Err(e) => {
                        result.error = Some(format!("ufw show added: {}", e));
                        result.duration_ms = start.elapsed().as_millis() as i32;
                        return result;
                    }
                };

                let deletions = rules_to_delete(&added, &action, direction, &port, proto_str);
                if deletions.is_empty() {
                    result.action = Action::None;
                    result.duration_ms = start.elapsed().as_millis() as i32;
                    return result;
                }

                if dry_run {
                    result.action = Action::Deleted;
                    result.changed = true;
                    result.duration_ms = start.elapsed().as_millis() as i32;
                    return result;
                }

                // ufw exits 0 for "Could not delete non-existent rule", so a
                // change is claimed only when it says a rule was deleted.
                for args in &deletions {
                    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                    match self.runner.run("ufw", &arg_refs) {
                        Ok(o) if !o.status.success() => {
                            let stderr = String::from_utf8_lossy(&o.stderr);
                            result.error = Some(format!("ufw delete: {}", stderr));
                            break;
                        }
                        Ok(o) => {
                            if String::from_utf8_lossy(&o.stdout).contains("Rule deleted") {
                                result.action = Action::Deleted;
                                result.changed = true;
                            }
                        }
                        Err(e) => {
                            result.error = Some(format!("ufw delete: {}", e));
                            break;
                        }
                    }
                }
            }
            _ => {
                result.error = Some(format!("firewall executor: unknown state {:?}", state));
            }
        }

        result.duration_ms = start.elapsed().as_millis() as i32;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executors::test_support::mock::*;

    #[test]
    fn missing_port_errors() {
        let mock = MockRunner::new(vec![]);
        let exec = FirewallExecutor {
            runner: Box::new(mock),
        };
        let result = exec.execute(&make_params(&[]), false);
        assert!(result.error.is_some());
        assert!(result.error.unwrap().contains("port param is required"));
    }

    #[test]
    fn present_missing_action_errors() {
        let mock = MockRunner::new(vec![]);
        let exec = FirewallExecutor {
            runner: Box::new(mock),
        };
        let result = exec.execute(&make_params(&[("port", "443"), ("state", "present")]), false);
        assert!(result.error.is_some());
        assert!(
            result
                .error
                .unwrap()
                .contains("action param is required")
        );
    }

    #[test]
    fn present_rule_already_exists() {
        let ufw_status = ok_output(
            "Status: active\n\
             22/tcp                     ALLOW IN    Anywhere\n\
             443/tcp                    ALLOW IN    Anywhere\n",
        );
        let mock = MockRunner::new(vec![ufw_status]);
        let exec = FirewallExecutor {
            runner: Box::new(mock),
        };
        let result = exec.execute(
            &make_params(&[
                ("port", "443"),
                ("proto", "tcp"),
                ("action", "allow"),
                ("state", "present"),
            ]),
            false,
        );
        assert_eq!(result.action, Action::None);
        assert!(!result.changed);
        assert!(result.error.is_none());
    }

    #[test]
    fn present_rule_created() {
        let ufw_status = ok_output(
            "Status: active\n\
             22/tcp                     ALLOW IN    Anywhere\n",
        );
        let ufw_allow = ok_output("Rule added");
        let mock = MockRunner::new(vec![ufw_status, ufw_allow]);
        let calls = mock.calls.clone();
        let exec = FirewallExecutor {
            runner: Box::new(mock),
        };
        let result = exec.execute(
            &make_params(&[
                ("port", "443"),
                ("proto", "tcp"),
                ("action", "allow"),
                ("state", "present"),
            ]),
            false,
        );
        assert_eq!(result.action, Action::Created);
        assert!(result.changed);
        assert!(result.error.is_none());

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].0, "ufw");
        assert!(calls[1].1.contains(&"443/tcp".to_string()));
    }

    #[test]
    fn absent_rule_not_found() {
        let (exec, calls) = firewall_with(vec![ok_output(UFW_ADDED)]);
        let result = exec.execute(
            &make_params(&[("port", "443"), ("proto", "tcp"), ("state", "absent")]),
            false,
        );
        assert_eq!(result.action, Action::None);
        assert!(!result.changed);
        assert_eq!(calls.lock().unwrap().len(), 1, "show added only, no delete");
    }

    #[test]
    fn absent_rule_deleted() {
        let (exec, calls) = firewall_with(vec![ok_output(UFW_ADDED), ok_output("Rule deleted\nRule deleted (v6)\n")]);
        let result = exec.execute(
            &make_params(&[("port", "22"), ("proto", "tcp"), ("action", "allow"), ("state", "absent")]),
            false,
        );
        assert_eq!(result.action, Action::Deleted);
        assert!(result.changed);
        assert!(result.error.is_none());
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        // The stored rule is deleted as stored, minus its comment.
        assert_eq!(calls[1].1, vec!["delete", "allow", "22/tcp"]);
    }

    // The danlap case: a rule scoped to a source range. Rebuilding the delete
    // from the resource's params (`ufw delete allow 8080/tcp`) names a
    // different rule, so it must be deleted in its stored form.
    #[test]
    fn absent_deletes_source_scoped_rule() {
        let added = "ufw allow from 192.168.0.0/16 to any port 8080 proto tcp\n";
        let (exec, calls) = firewall_with(vec![ok_output(added), ok_output("Rule deleted\n")]);
        let result = exec.execute(
            &make_params(&[("port", "8080"), ("proto", "tcp"), ("action", "allow"), ("state", "absent")]),
            false,
        );
        assert_eq!(result.action, Action::Deleted);
        assert!(result.changed);
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls[1].1,
            vec!["delete", "allow", "from", "192.168.0.0/16", "to", "any", "port", "8080", "proto", "tcp"]
        );
    }

    // ufw exits 0 when nothing matched; that must not read as a change.
    #[test]
    fn absent_nonexistent_delete_is_not_a_change() {
        let (exec, _) = firewall_with(vec![ok_output(UFW_ADDED), ok_output("Could not delete non-existent rule\n")]);
        let result = exec.execute(
            &make_params(&[("port", "22"), ("proto", "tcp"), ("action", "allow"), ("state", "absent")]),
            false,
        );
        assert_eq!(result.action, Action::None);
        assert!(!result.changed);
        assert!(result.error.is_none());
    }

    #[test]
    fn absent_dry_run_does_not_delete() {
        let (exec, calls) = firewall_with(vec![ok_output(UFW_ADDED)]);
        let result = exec.execute(
            &make_params(&[("port", "22"), ("proto", "tcp"), ("action", "allow"), ("state", "absent")]),
            true,
        );
        assert_eq!(result.action, Action::Deleted);
        assert!(result.changed);
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn rules_to_delete_matching() {
        let added = "ufw allow from 192.168.1.78 to any port 68 proto udp comment 'trusted 53'\n\
            ufw deny 68/udp\n\
            ufw allow out 53/udp\n\
            ufw allow 53/udp\n";
        // Action is matched: retracting the allow leaves the deny.
        assert_eq!(
            rules_to_delete(added, "allow", "in", "68", "udp"),
            vec![vec!["delete", "allow", "from", "192.168.1.78", "to", "any", "port", "68", "proto", "udp"]]
        );
        // No action given: every rule on the port goes.
        assert_eq!(rules_to_delete(added, "", "in", "68", "udp").len(), 2);
        // Direction is matched.
        assert_eq!(rules_to_delete(added, "allow", "out", "53", "udp"), vec![vec!["delete", "allow", "out", "53/udp"]]);
        assert_eq!(rules_to_delete(added, "allow", "in", "53", "udp"), vec![vec!["delete", "allow", "53/udp"]]);
        // Proto is matched, and a port in a comment never is.
        assert!(rules_to_delete(added, "allow", "in", "68", "tcp").is_empty());
    }

    #[test]
    fn present_with_comment_uses_verbose_form() {
        let ufw_status = ok_output(
            "Status: active\n\
             22/tcp                     ALLOW IN    Anywhere\n",
        );
        let ufw_allow = ok_output("Rule added");
        let mock = MockRunner::new(vec![ufw_status, ufw_allow]);
        let calls = mock.calls.clone();
        let exec = FirewallExecutor {
            runner: Box::new(mock),
        };
        let result = exec.execute(
            &make_params(&[
                ("port", "443"),
                ("proto", "tcp"),
                ("action", "allow"),
                ("state", "present"),
                ("comment", "HTTPS access"),
            ]),
            false,
        );
        assert_eq!(result.action, Action::Created);
        assert!(result.changed);
        assert!(result.error.is_none());

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        // Comment forces verbose form: ufw allow proto tcp from any to any port 443 comment "HTTPS access"
        let args = &calls[1].1;
        assert!(args.contains(&"from".to_string()), "comment must trigger verbose form");
        assert!(args.contains(&"comment".to_string()));
        assert!(args.contains(&"HTTPS access".to_string()));
        assert!(!args.contains(&"443/tcp".to_string()), "verbose form must not use port/proto shorthand");
        // proto must come before from (UFW syntax requirement)
        let proto_pos = args.iter().position(|a| a == "proto").unwrap();
        let from_pos = args.iter().position(|a| a == "from").unwrap();
        assert!(proto_pos < from_pos, "proto must precede from in UFW verbose syntax");
    }

    #[test]
    fn dry_run_does_not_call_ufw_mutate() {
        let ufw_status = ok_output(
            "Status: active\n\
             22/tcp                     ALLOW IN    Anywhere\n",
        );
        let mock = MockRunner::new(vec![ufw_status]);
        let calls = mock.calls.clone();
        let exec = FirewallExecutor {
            runner: Box::new(mock),
        };
        let result = exec.execute(
            &make_params(&[
                ("port", "443"),
                ("proto", "tcp"),
                ("action", "allow"),
                ("state", "present"),
            ]),
            true,
        );
        assert_eq!(result.action, Action::Created);
        assert!(result.changed);

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "dry_run should only call ufw status, not ufw allow");
    }

    #[test]
    fn unknown_state_errors() {
        let mock = MockRunner::new(vec![]);
        let exec = FirewallExecutor {
            runner: Box::new(mock),
        };
        let result = exec.execute(
            &make_params(&[
                ("port", "443"),
                ("action", "allow"),
                ("state", "bogus"),
            ]),
            false,
        );
        assert!(result.error.is_some());
        assert!(result.error.unwrap().contains("unknown state"));
    }

    const UFW_INACTIVE: &str = "Status: inactive\n";
    const UFW_ADDED: &str = "Added user rules (see 'ufw status' for running firewall):\n\
        ufw allow 22/tcp comment 'SSH 8080 access'\n\
        ufw allow from 192.168.1.78 to any port 68 proto udp comment 'vigo: trusted DHCP 1531'\n";

    fn firewall_with(outputs: Vec<std::process::Output>) -> (FirewallExecutor, CallLog) {
        let mock = MockRunner::new(outputs);
        let calls = mock.calls.clone();
        (FirewallExecutor { runner: Box::new(mock) }, calls)
    }

    // ufw installed but never enabled: an added rule must read as present, so
    // the executor does not re-add it (and report a change) on every run.
    #[test]
    fn inactive_ufw_short_form_rule_is_present() {
        let (exec, calls) = firewall_with(vec![ok_output(UFW_INACTIVE), ok_output(UFW_ADDED)]);
        let result = exec.execute(
            &make_params(&[("port", "22"), ("proto", "tcp"), ("action", "allow"), ("state", "present")]),
            false,
        );
        assert_eq!(result.action, Action::None);
        assert!(!result.changed);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "status + show added only, no ufw allow");
        assert_eq!(calls[1].1, vec!["show".to_string(), "added".to_string()]);
    }

    #[test]
    fn inactive_ufw_full_form_rule_is_present() {
        let (exec, _) = firewall_with(vec![ok_output(UFW_INACTIVE), ok_output(UFW_ADDED)]);
        let result = exec.execute(
            &make_params(&[("port", "68"), ("proto", "udp"), ("from", "192.168.1.78"), ("action", "allow"), ("state", "present")]),
            false,
        );
        assert_eq!(result.action, Action::None);
        assert!(!result.changed);
    }

    #[test]
    fn inactive_ufw_missing_rule_is_added() {
        let (exec, calls) = firewall_with(vec![ok_output(UFW_INACTIVE), ok_output(UFW_ADDED), ok_output("Rule added")]);
        let result = exec.execute(
            &make_params(&[("port", "443"), ("proto", "tcp"), ("action", "allow"), ("state", "present")]),
            false,
        );
        assert_eq!(result.action, Action::Created);
        assert!(result.changed);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[2].1.contains(&"443/tcp".to_string()));
    }

    #[test]
    fn added_rule_matching() {
        // Wrong proto, a port inside a comment, and a port prefix never match.
        assert!(!added_rule_exists(UFW_ADDED, "22", "udp"));
        assert!(!added_rule_exists(UFW_ADDED, "8080", "any"));
        assert!(!added_rule_exists(UFW_ADDED, "2", "tcp"));
        assert!(added_rule_exists(UFW_ADDED, "22", "any"));
        assert!(added_rule_exists(UFW_ADDED, "68", "udp"));
        assert!(!added_rule_exists(UFW_ADDED, "68", "tcp"));
    }
}
