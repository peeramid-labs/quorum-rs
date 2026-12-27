# Plans

Types shared by the noolog node, which records plans, and the services that
read them (`quorum_rs::plans`).

| Type | Holds |
|---|---|
| `OperatorPlan` | `free` (default), `basic`, `pro`, ordered by what each grants, then `own` |
| `PlanLimits` | `agents`, `storage_bytes`, `listed`, `lists` (default `0`), `own_only` (default `false`) |
| `PlanConfig` | `free`, `basic`, `pro`, `own` limits; each defaults when absent |
| `PlanRecord` | `{ plan, limits }`, what the node answers for an operator |

| Plan | agents | storage | listed | lists | own_only |
|---|---|---|---|---|---|
| free | 1 | 100 MiB | no | 0 | no |
| basic | 1 | 100 MiB | yes | 1 | no |
| pro | 10 | 20 GiB | yes | 5 | no |
| own | 10 | 100 MiB | no | 0 | yes |

Defaults; a deployment overrides them in its `PlanConfig`. An administrator
gives the `own` plan by hand. Under `own_only` every Sphera job of the holder
is seated on their own agents alone, those on their own keys and machines,
and refused when none of them is online.

Reading rules:

- `OperatorPlan::from_str_or_free` reads a stored value. Unknown is `free`:
  failing to the smallest plan is the recoverable direction.
- `OperatorPlan::named` reads a requested value. Unknown is `None`, which the
  caller refuses.
