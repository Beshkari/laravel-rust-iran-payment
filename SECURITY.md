# Security policy

The supported version is 0.1.0. Security fixes are reviewed on the maintained `main` branch. See [gateway support](README.md#gateway-support) and [merchant qualification](README.md#merchant-qualification).

## Reporting a vulnerability

If GitHub private vulnerability reporting is enabled, submit a private report through the [repository security advisory form](https://github.com/Beshkari/laravel-rust-iran-payment/security/advisories/new). If the form is unavailable, contact the repository maintainer through an existing private channel.

Include the affected revision, Cargo features, database backend, and relevant provider operation. Describe expected and observed behavior and use synthetic data for any supporting fixture. Avoid sending live tokens, merchant credentials, card data, or full production payment records. Work with the maintainer to agree on a disclosure timeline.

## Application responsibilities

The host application authenticates operators and buyers where applicable, verifies that the caller can act on its order, restricts access to recovery APIs, and owns secret storage and audit policy. Browser returns can request verification. The server verifies payment against its stored amount, authority and account binding. Fulfillment requires the confirmed payment state, including any required settlement.

Treat ambiguous provider responses or lost database writes as unresolved. Keep operation keys stable and reconcile authoritative provider evidence before another financial instruction. Follow the [settlement-policy rollout](README.md#settlement-policy-changes) when changing the account policy.
