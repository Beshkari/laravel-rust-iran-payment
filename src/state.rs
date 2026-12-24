/// Durable lifecycle state of one checkout attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaymentState {
    Created,
    Pending,
    Verified,
    Settled,
    Failed,
    Cancelled,
    Expired,
    Reversed,
    PartiallyRefunded,
    Refunded,
    Unknown,
}

impl PaymentState {
    pub const fn permits(self, next: Self) -> bool {
        use PaymentState::*;
        matches!(
            (self, next),
            (Created, Unknown | Cancelled | Expired)
                | (
                    Pending,
                    Pending | Verified | Unknown | Cancelled | Expired | Failed
                )
                | (
                    Verified,
                    Settled | Reversed | Refunded | PartiallyRefunded | Unknown
                )
                | (Settled, Reversed | PartiallyRefunded | Refunded | Unknown)
                | (PartiallyRefunded, PartiallyRefunded | Refunded | Unknown)
                | (
                    Unknown,
                    Unknown
                        | Pending
                        | Verified
                        | Settled
                        | Failed
                        | Cancelled
                        | Expired
                        | Reversed
                        | PartiallyRefunded
                        | Refunded
                )
        )
    }

    pub const fn allows_new_attempt(self) -> bool {
        matches!(self, Self::Failed | Self::Cancelled | Self::Expired)
    }
}

#[cfg(test)]
mod tests {
    use super::PaymentState::*;

    #[test]
    fn checkout_transition_safety_properties_hold_for_every_state() {
        let states = [
            Created,
            Pending,
            Verified,
            Settled,
            Failed,
            Cancelled,
            Expired,
            Reversed,
            PartiallyRefunded,
            Refunded,
            Unknown,
        ];
        for from in states {
            assert_eq!(
                from.allows_new_attempt(),
                matches!(from, Failed | Cancelled | Expired)
            );
            for to in states {
                if matches!(from, Failed | Cancelled | Expired | Reversed | Refunded) {
                    assert!(!from.permits(to), "{from:?} to {to:?}");
                }
                if from.permits(to) {
                    assert_ne!(to, Created);
                    if to == Verified {
                        assert!(matches!(from, Pending | Unknown));
                    }
                    if to == Settled {
                        assert!(matches!(from, Verified | Unknown));
                    }
                }
            }
        }
    }
}
