(import '../library.jsonnet') + {
  pg+: {
    members+: {
      alice+: { email: 'alice@elsewhere.test' },
    },
    audit_events: {},
  },
}
