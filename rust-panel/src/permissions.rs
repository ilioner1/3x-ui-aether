#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Owner,
    RestrictedOwner,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    CreateClient,
    ListClientInboundChoices,
    ReadDelegatedAdmins,
    CreateDelegatedAdmin,
    UpdateDelegatedAdmin,
    DeleteDelegatedAdmin,
    AdjustDelegatedAdminQuota,
    ListInbounds,
    CreateInbound,
    UpdateInbound,
    DeleteInbound,
    ManageOutbounds,
    ManageRouting,
    ManageRestrictedOwners,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Forbidden;

impl Role {
    pub fn authorize(self, operation: Operation) -> Result<(), Forbidden> {
        use Operation::*;

        match (self, operation) {
            (Self::Owner, _) => Ok(()),
            (
                Self::RestrictedOwner,
                CreateClient
                | ListClientInboundChoices
                | ReadDelegatedAdmins
                | CreateDelegatedAdmin
                | UpdateDelegatedAdmin
                | DeleteDelegatedAdmin
                | AdjustDelegatedAdminQuota,
            ) => Ok(()),
            (Self::RestrictedOwner, _) => Err(Forbidden),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Forbidden, Operation::*, Role};

    #[test]
    fn restricted_owner_can_create_clients_and_manage_delegated_admins() {
        for operation in [
            CreateClient,
            ListClientInboundChoices,
            ReadDelegatedAdmins,
            CreateDelegatedAdmin,
            UpdateDelegatedAdmin,
            DeleteDelegatedAdmin,
            AdjustDelegatedAdminQuota,
        ] {
            assert_eq!(Role::RestrictedOwner.authorize(operation), Ok(()));
        }
    }

    #[test]
    fn restricted_owner_cannot_manage_configuration_or_owners() {
        for operation in [
            ListInbounds,
            CreateInbound,
            UpdateInbound,
            DeleteInbound,
            ManageOutbounds,
            ManageRouting,
            ManageRestrictedOwners,
        ] {
            assert_eq!(Role::RestrictedOwner.authorize(operation), Err(Forbidden));
            assert_eq!(Role::Owner.authorize(operation), Ok(()));
        }
    }
}
