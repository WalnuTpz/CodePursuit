---
name: dependency-upgrade
description: Upgrade or migrate a project dependency with its existing package tools, official change records, and relevant project checks.
---

# Dependency upgrade

Use this workflow when the user names a dependency and a target version or range. Work within the project's existing tools and permissions.

1. **Find the current version and its callers.** Check project guidance, Git changes, the manifest, lockfile and test commands. Trace imports, configuration, plugins, build scripts and tests. Determine whether the dependency is direct or transitive.
2. **Identify relevant upstream changes.** Consult the maintainer's release notes, changelog, migration guide or API reference for the versions involved. Find the first version that changes a behavior the project uses. Confirm the impact locally before acting on a release note or issue.
3. **Update the dependency.** Use the project's package manager to update the requested constraint and lockfile. Verify the resolved and installed versions in the environment used for project checks. Limit changes to the requested upgrade and necessary compatibility fixes.
4. **Test the affected behavior.** Make the smallest code or configuration changes the migration requires. Reuse project tests. Add a focused regression for a confirmed incompatibility when needed. Run the required checks and fix failures caused by the upgrade.
5. **Inspect the final diff, including the lockfile.** Report the previous and new resolved versions, the upstream source and version boundary, affected callers, commands and results. Identify failed or unavailable checks and untested environments.

An authorized upgrade includes dependency preparation and relevant project checks. Check user authorization and project rules before expanding the target, spending more, disclosing data, making an external commitment or taking an irreversible action.
