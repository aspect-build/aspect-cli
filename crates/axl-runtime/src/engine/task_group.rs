//! `task_group()`: the optional declaration of a command group.
//!
//! A group exists because tasks name it in `group = [...]`; it has no
//! definition of its own. A declaration only adds what the help shows about
//! it: a one-line description and the `aspect --help` category. It is picked
//! up the way tasks are, from an exported symbol of a discovered task file or
//! one a `use_task(...)` names, and also from a `config.axl`, which can add
//! the tasks it describes. It matches the group whose command path is its
//! `group` plus its own name. Which declaration wins when several match one
//! group, and the warning for one that matches none, are the CLI's business.

use std::path::PathBuf;
use std::sync::OnceLock;

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::GlobalsBuilder;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::list::UnpackList;
use starlark::values::{NoSerialize, ProvidesStaticType, StarlarkValue, starlark_value};

use super::category;
use super::names::{to_command_name, validate_command_name};
use super::store::Env;
use super::task::MAX_TASK_GROUPS;

/// What a group declaration says, detached from the Starlark heap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskGroupInfo {
    /// The group's command path, e.g. `["auth"]` or `["user", "nested"]`.
    pub path: Vec<String>,
    /// One line shown beside the group in help. Empty means none.
    pub description: String,
    /// The `aspect --help` category, as [`category::normalize`] stores it.
    /// Empty means it is taken from the group's tasks.
    pub category: String,
    /// Absolute path of the .axl file the declaration is in.
    pub defined_in: PathBuf,
    /// The module the declaration was evaluated in, which decides whose it
    /// is: `AXL_ROOT_MODULE_NAME` for the repo's own files and configs,
    /// `AXL_USER_MODULE_NAME` for `~/.aspect/config.axl`, otherwise a
    /// module's name (`aspect` for the builtins). Set at discovery; empty
    /// before.
    pub module: String,
}

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<TaskGroup>")]
pub struct TaskGroup {
    /// The group's own name, set by the first assignment that exports it.
    #[allocative(skip)]
    name: OnceLock<String>,
    parent: Vec<String>,
    description: String,
    category: String,
    defined_in: PathBuf,
}

starlark_simple_value!(TaskGroup);

#[starlark_value(type = "TaskGroup")]
impl<'v> StarlarkValue<'v> for TaskGroup {
    fn export_as(
        &self,
        variable_name: &str,
        _eval: &mut starlark::eval::Evaluator<'v, '_, '_>,
    ) -> starlark::Result<()> {
        if self.name.get().is_some() {
            return Ok(());
        }
        let name = to_command_name(variable_name);
        validate_command_name(&name, "task_group")
            .map_err(|e| starlark::Error::new_other(anyhow::anyhow!(e)))?;
        let _ = self.name.set(name);
        Ok(())
    }
}

impl TaskGroup {
    /// The declaration as plain data, or `None` while it has not been
    /// exported under a name. Its `module` is left empty for the caller,
    /// which knows the scope it evaluated the file in.
    pub fn info(&self) -> Option<TaskGroupInfo> {
        let mut path = self.parent.clone();
        path.push(self.name.get()?.clone());
        Some(TaskGroupInfo {
            path,
            description: self.description.clone(),
            category: self.category.clone(),
            defined_in: self.defined_in.clone(),
            module: String::new(),
        })
    }
}

#[starlark_module]
pub fn register_globals(globals: &mut GlobalsBuilder) {
    /// Declares a command group's description and help category. Optional:
    /// a group exists as soon as a task names it in `group = [...]`, and an
    /// undeclared group is listed with its members alone.
    ///
    /// Assign the result to a **snake_case** variable: the group's name is
    /// derived from it the way a task's kind is (`output_bases` →
    /// `output-bases`). `group` is the path of the group it sits in, empty for
    /// a top-level group, so the declaration matches the group at `group` plus
    /// its name. It is picked up like a task: exported from a task file the
    /// CLI discovers or named by a module's `use_task(...)`, and also when a
    /// `config.axl` exports it. The repo's declarations override the user's
    /// `~/.aspect/config.axl`, which overrides third-party modules', which
    /// override the builtin `@aspect` ones, field by field: an empty field
    /// keeps the one below.
    ///
    /// - `description`: one line shown beside the group in `aspect --help`,
    ///   before its member list, and at the top of `aspect <group> --help`.
    /// - `category`: the `aspect --help` section, as for `task()`. Omitted,
    ///   the group takes the category most of its tasks declare, a tie going
    ///   to the section listed first; a nested group's declared category
    ///   counts for each task in it. A nested group's own category shows
    ///   nowhere else, since only top-level commands are sorted into sections.
    ///
    /// ## Example
    ///
    /// ```starlark
    /// deploy = task_group(
    ///     description = "Ship services to staging and production",
    ///     category = "Release",
    /// )
    ///
    /// canary = task(
    ///     group = ["deploy"],
    ///     summary = "Roll a canary out to one region",
    ///     implementation = _canary_impl,
    /// )
    /// ```
    fn task_group<'v>(
        #[starlark(require = named, default = String::new())] description: String,
        #[starlark(require = named, default = String::new())] category: String,
        #[starlark(require = named, default = UnpackList::default())] group: UnpackList<String>,
        eval: &mut starlark::eval::Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<TaskGroup> {
        if group.items.len() >= MAX_TASK_GROUPS {
            return Err(anyhow::anyhow!(
                "task_group cannot be nested more than {} levels deep",
                MAX_TASK_GROUPS,
            ));
        }
        for g in &group.items {
            validate_command_name(g, "group").map_err(|e| anyhow::anyhow!(e))?;
        }
        let category =
            category::normalize(&category, "task_group").map_err(|e| anyhow::anyhow!(e))?;
        if description.chars().any(char::is_control) {
            return Err(anyhow::anyhow!(
                "task_group description must be a single line with no control characters"
            ));
        }
        Ok(TaskGroup {
            name: OnceLock::new(),
            parent: group.items,
            description,
            category,
            defined_in: Env::current_script_path(eval)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::axl_check;

    fn eval_err(code: &str) -> String {
        axl_check!(code)
            .map(|_| ())
            .expect_err("expected evaluation to fail")
            .to_string()
    }

    #[test]
    fn a_declaration_evaluates() {
        axl_check!(
            r#"
deploy = task_group(description = "Ship it", category = "build")
nested = task_group(group = ["deploy"])
"#
        )
        .expect("valid declarations");
    }

    #[test]
    fn a_category_ending_in_a_colon_is_rejected() {
        let err = eval_err(r#"deploy = task_group(category = "Deploy:")"#);
        assert!(err.contains("cannot end with ':'"), "{err}");
    }

    #[test]
    fn a_multi_line_description_is_rejected() {
        let err = eval_err("deploy = task_group(description = \"a\\nb\")");
        assert!(err.contains("single line"), "{err}");
    }

    #[test]
    fn a_bad_parent_name_is_rejected() {
        let err = eval_err(r#"deploy = task_group(group = ["Bad"])"#);
        assert!(err.contains("lowercase"), "{err}");
    }

    /// A task takes up to `MAX_TASK_GROUPS` (5) group levels, so the deepest
    /// group sits under four others.
    #[test]
    fn nesting_is_capped_like_tasks() {
        axl_check!(r#"deep = task_group(group = ["a", "b", "c", "d"])"#)
            .expect("the deepest group a task can name");
        let err = eval_err(r#"deeper = task_group(group = ["a", "b", "c", "d", "e"])"#);
        assert!(err.contains("levels deep"), "{err}");
    }

    #[test]
    fn a_description_with_control_characters_is_rejected() {
        let err = eval_err("deploy = task_group(description = \"a\\x1b[1mb\")");
        assert!(err.contains("control characters"), "{err}");
    }
}
