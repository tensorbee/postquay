# F-086 working review, pass 1

Reviewed the F-086 working diff on 1da65fa for tenancy and normal entry points. Project access derives from the authenticated organisation and the current account's explicit grant. A project grant also gates joining its default channel. Existing channel membership continues to gate message access. Fleet attachment resolves the channel by its project association inside the authenticated server request. A project role and a channel agent can carry distinct names.

The disposable onboarding fixture created separate projects with overlapping `infra` and `build` roles and checked each project's repositories, branches and machine metadata. A participant granted access to one project was refused in the other project. The direct channel join in the backup regression also refused that participant without a project grant. A second device was refused an already-held lease.

Verdict: clean
