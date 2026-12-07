(import '../library.jsonnet') + {
  pg+: {
    members+: {
      bruno: {
        library_id: '@pg.libraries.central',
        first_name: 'Bruno',
        subscriptions: {
          bruno_trial: { start_date: '2026-03-01', end_date: '2026-08-31', monthly_fee: 17.5 },
        },
      },
    },
    loans: {
      first_loan: { lender_id: '@pg.members.alice', borrower_id: '@pg.members.bruno', day: '2026-03-02' },
    },
  },
}
