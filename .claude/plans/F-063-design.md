# F-063, Identify people and hosts in the terminal preview

## Scope
Show the agent and a fictional username@hostname in the Ratatui sandbox per docs/experience.md. Leave live enrolment to F-064.

## Design
Use channel-scoped device labels with distinct local, sample peer and historical origin values. Keep a paged roster behind I. Always show both endpoints in an assignment confirmation.

## Tests
Exercise local switches, same agent name in two channels, device changes, compact terminal output, roster paging, confirmation and dismissal.

## Risks
Keep real host data out of the offline demo. Never route work by display labels. Keep the old agent name after handover.

## Documentation
Update the README, keyboard help and dashboard captures. No database migration.
