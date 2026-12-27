# Scope

- Keep the service table explicit. Arbitrary services, user templates and automation edits could bypass confirmation.
- Leave pairing and vendor protocols to Home Assistant. Device-specific constraints and alarm PIN entry remain server-side to avoid collecting credentials.
- Use immediate REST observations. Waiting for a final physical state needs device-specific completion rules.
