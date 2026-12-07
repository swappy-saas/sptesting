(import '../library.jsonnet') + {
  postgres+: {
    members+: {
      alice+: { email: 'alice@elsewhere.test' },
    },
    audit_events: {},
  },
}
