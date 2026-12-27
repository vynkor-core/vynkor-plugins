# Home scope

- Leave vendor pairing and direct Thread/Matter support to existing bridges until there is a native commissioning workflow.
- Keep Home Assistant services on an explicit list. Arbitrary services, templates and automation edits could bypass confirmation.
- Leave alarm PIN entry to Home Assistant to keep credentials out of action inputs.
- Report immediate state after commands. Waiting for physical completion needs device-specific rules.
