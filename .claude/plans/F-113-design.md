# F-113 · Setup, CLI and guide usability

## Scope

Align onboarding terminology, command locations and diagnostics on one computer and on a team server. See the [product design](../../docs/hld/21-product-usability.md#setup-help-and-recovery).

## Design

Put the expected outcome and one concrete recovery action at the relevant step. Distinguish installer URL, server address and invite. Retain machine-readable command output and semantics.

## Tests

Follow documented routes in clean fixtures. Exercise expired invite, missing harness, unreachable loopback server and the manual inbox fallback. Run guide command validation.

## Risks

Keep credential material, environment-specific paths and unverified delivery capabilities out of portable copy.

## Documentation

Update the interactive help and relevant setup and operator guide sections.
