//! Who holds a lease, and which of two claims wins.

/// One generation of owner. The owner chooses the epoch; a higher one wins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseClaim {
    pub owner: String,
    pub epoch: u64,
}

/// What a claim does to the lease that is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseDecision {
    /// There is no lease yet.
    Create,
    /// The same owner and epoch. The lease must still be live:
    /// [`super::LeaseFence::renew`] refuses one that has ended.
    Renew,
    /// A higher epoch, whoever owns it: the current holder's work ends first.
    TakeOver,
    /// A lower epoch, or the same epoch with another owner.
    Lost,
}

impl LeaseClaim {
    pub fn new(owner: impl Into<String>, epoch: u64) -> Self {
        Self {
            owner: owner.into(),
            epoch,
        }
    }

    /// Decide what this claim does to `current`. For an ended lease, pass its
    /// last claim: otherwise an old epoch could come back after it.
    pub fn against(&self, current: Option<&LeaseClaim>) -> LeaseDecision {
        match current {
            None => LeaseDecision::Create,
            Some(current) if self.epoch > current.epoch => LeaseDecision::TakeOver,
            Some(current) if self == current => LeaseDecision::Renew,
            Some(_) => LeaseDecision::Lost,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_comparison_has_one_answer_per_row() {
        let current = LeaseClaim::new("runner-7", 12);
        for (owner, epoch, expected) in [
            ("runner-7", 12, LeaseDecision::Renew),
            ("runner-7", 13, LeaseDecision::TakeOver),
            ("runner-8", 13, LeaseDecision::TakeOver),
            ("runner-7", 11, LeaseDecision::Lost),
            ("runner-8", 11, LeaseDecision::Lost),
            ("runner-8", 12, LeaseDecision::Lost),
        ] {
            assert_eq!(
                LeaseClaim::new(owner, epoch).against(Some(&current)),
                expected,
                "{owner} at epoch {epoch}"
            );
        }
        assert_eq!(current.against(None), LeaseDecision::Create);
    }
}
