# Scope

- Public OSRM provides driving routes. Other modes and traffic estimates need a routing service with explicit support.
- Live location needs a device source and user consent. Home stays an optional, fixed origin.
- Bulk geocoding and autocomplete would overload shared public servers. Keep requests user initiated.
- Offline maps require local datasets, updates and storage management. This release relies on HTTPS services.
