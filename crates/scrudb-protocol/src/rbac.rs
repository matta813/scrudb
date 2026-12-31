//! Role-based access control (RBAC) with role inheritance and privilege checks.

use std::collections::{HashMap, HashSet, VecDeque};

use scrudb_common::{DbError, Result, SqlState};

/// SQLSTATE code for `insufficient_privilege` (`42501`).
pub const INSUFFICIENT_PRIVILEGE: SqlState = SqlState::new("42501");

/// Database privilege kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Privilege {
    /// Read rows from a relation.
    Select,
    /// Insert rows into a relation.
    Insert,
    /// Modify existing rows.
    Update,
    /// Delete rows.
    Delete,
    /// Create objects (tables, indexes, schemas).
    Create,
    /// Bypass all privilege checks.
    Superuser,
}

/// Database role definition supporting inheritance from parent roles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Role {
    /// Role name.
    pub name: String,
    /// Whether this role implicitly holds all privileges.
    pub is_superuser: bool,
    /// Whether this role may authenticate directly.
    pub can_login: bool,
    /// Parent roles from which this role inherits privileges.
    pub member_of: HashSet<String>,
}

impl Role {
    /// Creates a standard login role with no superuser flag.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            is_superuser: false,
            can_login: true,
            member_of: HashSet::new(),
        }
    }

    /// Creates a superuser role.
    pub fn superuser(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            is_superuser: true,
            can_login: true,
            member_of: HashSet::new(),
        }
    }
}

/// A set of privileges granted to a role on an object (or `"*"` for all objects).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Grant {
    /// Recipient role name.
    pub role: String,
    /// Target object name (or `"*"` wildcard).
    pub object: String,
    /// Granted privileges.
    pub privileges: HashSet<Privilege>,
}

/// In-memory RBAC registry evaluating role inheritance and object privileges.
#[derive(Clone, Debug, Default)]
pub struct AccessControl {
    roles: HashMap<String, Role>,
    grants: HashMap<(String, String), HashSet<Privilege>>,
}

impl AccessControl {
    /// Creates an empty [`AccessControl`] registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces a role definition.
    pub fn create_role(&mut self, role: Role) {
        self.roles.insert(role.name.clone(), role);
    }

    /// Looks up a role by name.
    pub fn get_role(&self, name: &str) -> Option<&Role> {
        self.roles.get(name)
    }

    /// Grants membership of `parent_role` to `member_role` (so `member_role` inherits `parent_role`).
    ///
    /// Rejects missing roles and cycles in the inheritance graph.
    pub fn grant_role(&mut self, parent_role: &str, member_role: &str) -> Result<()> {
        if !self.roles.contains_key(parent_role) {
            return Err(DbError::invalid_input(format!(
                "role '{parent_role}' does not exist"
            )));
        }
        if !self.roles.contains_key(member_role) {
            return Err(DbError::invalid_input(format!(
                "role '{member_role}' does not exist"
            )));
        }
        if parent_role == member_role || self.effective_roles(parent_role).contains(member_role) {
            return Err(DbError::invalid_input(format!(
                "circular role membership between '{parent_role}' and '{member_role}'"
            )));
        }
        if let Some(role) = self.roles.get_mut(member_role) {
            role.member_of.insert(parent_role.to_string());
        }
        Ok(())
    }

    /// Grants a privilege on `object` (use `"*"` for all objects) to `role`.
    pub fn grant_privilege(
        &mut self,
        role: &str,
        object: &str,
        privilege: Privilege,
    ) -> Result<()> {
        if !self.roles.contains_key(role) {
            return Err(DbError::invalid_input(format!(
                "role '{role}' does not exist"
            )));
        }
        self.grants
            .entry((role.to_string(), object.to_string()))
            .or_default()
            .insert(privilege);
        Ok(())
    }

    /// Revokes a privilege on `object` directly from `role`.
    pub fn revoke_privilege(&mut self, role: &str, object: &str, privilege: Privilege) -> bool {
        if let Some(set) = self.grants.get_mut(&(role.to_string(), object.to_string())) {
            let removed = set.remove(&privilege);
            if set.is_empty() {
                self.grants.remove(&(role.to_string(), object.to_string()));
            }
            removed
        } else {
            false
        }
    }

    /// Returns all active [`Grant`] entries.
    pub fn grants(&self) -> Vec<Grant> {
        self.grants
            .iter()
            .map(|((role, object), privileges)| Grant {
                role: role.clone(),
                object: object.clone(),
                privileges: privileges.clone(),
            })
            .collect()
    }

    /// Returns `role` together with all transitively inherited parent roles.
    pub fn effective_roles(&self, role: &str) -> HashSet<String> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        if self.roles.contains_key(role) {
            visited.insert(role.to_string());
            queue.push_back(role.to_string());
        }
        while let Some(current) = queue.pop_front() {
            if let Some(def) = self.roles.get(&current) {
                for parent in &def.member_of {
                    if visited.insert(parent.clone()) {
                        queue.push_back(parent.clone());
                    }
                }
            }
        }
        visited
    }

    /// Checks whether `role` (or any inherited role) holds `privilege` on `object`.
    pub fn has_privilege(&self, role: &str, object: &str, privilege: Privilege) -> bool {
        let effective = self.effective_roles(role);
        for r in &effective {
            if let Some(def) = self.roles.get(r)
                && def.is_superuser
            {
                return true;
            }
            if let Some(wildcard) = self.grants.get(&(r.clone(), "*".to_string()))
                && (wildcard.contains(&Privilege::Superuser) || wildcard.contains(&privilege))
            {
                return true;
            }
            if let Some(direct) = self.grants.get(&(r.clone(), object.to_string()))
                && (direct.contains(&Privilege::Superuser) || direct.contains(&privilege))
            {
                return true;
            }
        }
        false
    }

    /// Enforces that `role` holds `privilege` on `object`, returning SQLSTATE `42501` otherwise.
    pub fn check_privilege(&self, role: &str, object: &str, privilege: Privilege) -> Result<()> {
        if self.has_privilege(role, object, privilege) {
            Ok(())
        } else {
            Err(DbError::invalid_input(format!(
                "permission denied for role '{role}' on '{object}' ({privilege:?})"
            ))
            .with_sql_state(INSUFFICIENT_PRIVILEGE))
        }
    }
}
