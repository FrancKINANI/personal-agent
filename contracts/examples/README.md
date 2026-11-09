# Contract examples

These files turn the canonical contracts into instances that can actually be
checked. They supply the **Contract** level of evidence required by [Acceptance
and release](../../ACCEPTANCE_AND_RELEASE_SPEC.md), which asks for valid and
invalid examples for every schema.

## Layout

| Path | Meaning |
|---|---|
| `valid/` | Instances that must validate, each matching exactly one root document of the `oneOf` in [`../core-contracts.schema.json`](../core-contracts.schema.json) (32 current examples). |
| `invalid/` | Instances that must be rejected, each for the specific reason declared in `cases.json`. |
| `cases.json` | Declares, per invalid example, the root branch it targets (`def`) and the error that must be reported (`expect`: `instancePath` + JSON Schema `keyword`). |
| `../state-transitions.json` | Machine-readable allowed edges for project, task and module activation lifecycles. |
| `transitions.json` | One positive example for every allowed edge, plus forbidden-edge examples for each lifecycle. |

## Running the check

```bash
cd tools/contract-check
npm install
npm run check     # exits 1 on any failure
npm run report    # prints the branch and errors found per invalid example
```

The same check runs in CI on every push and pull request
(`.github/workflows/contract-check.yml`).

## What is covered

- All nine root documents: `UserRequest`, `CommandDecision`, `ModuleInvocation`,
  `ModuleResponse`, `ModuleManifest`, `ApprovalRequest`, `WorkflowState`,
  `WorkflowEvent`, `KernelCommand`.
- All **twenty-two** kernel operations, each with a typed `input` selected through
  the conditional branches of `KernelCommand`. The target (`workflow_id`) and the
  concurrency precondition (`expected_revision`) live only on the envelope; the
  operation `input` carries payload only.
- `KernelCommand.origin`, which attributes a command to an actor other than the
  owner principal (for example an agent proposal converted into a command):
  `actor_type`, `actor_id`, `actor_version`, `proposal_ref`. The field is
  optional (omitted means the owner acts directly); a non-owner origin must
  carry `actor_id` and `actor_version`, and an agent origin also needs
  `proposal_ref`. One valid agent-origin task mutation and one invalid
  `actor_type` are included.
- Item-level definitions reached through those documents — `ContextItem`,
  `CapabilityGrant`, `ProposedAction`, `Evidence`, `Error`, `Task`, `Decision`,
  `Provenance`, `Dependency`, `DataHandling`, `Limits` and the per-operation
  input shapes.
- Enforced formats: `format: date-time` is asserted, not merely annotated, which
  is the property the interface specification demands of the validator.

## What is not covered

- **State transitions.** Module activation states and project/task status edges
  and declared guards are represented in `state-transitions.json` and exercised
  by `transitions.json`. The checker verifies declared boolean facts against each
  guard, but does not prove those facts are derived correctly from stored
  approvals, task dependencies or completion evidence. Those source-data and
  authorization checks remain component-level acceptance cases.
- **Semantic rules.** Authorization, routing, classification decisions, revision
  conflicts, idempotency and the completeness rule for a non-owner `origin` are
  behavioral properties of the kernel. A schema check cannot observe
  them; they belong to the component, integration and security levels of
  evidence.

## Conventions for new examples

- File name: `<RootDocument>.<case>.json` for a root document, or
  `<RootDocument>.<operation>.<case>.json` when the example targets one
  operation.
- A new invalid example must add its entry to `cases.json` in the same change;
  the check fails when an invalid example has no declared expectation, so that a
  rejection for the wrong reason cannot look like a success.
- Instances are written in English and must stay free of real personal data.
