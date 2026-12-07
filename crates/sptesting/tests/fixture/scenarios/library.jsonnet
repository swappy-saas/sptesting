{
  pg: {
    libraries: {
      central: { name: 'Central Library' },
    },
    sections: {
      fiction: { library_id: '@pg.libraries.central', name: 'Fiction', head_member_id: '@pg.members.claire' },
    },
    roles: {
      borrower: { library_id: '@pg.libraries.central', name: 'Borrower' },
      manager: { library_id: '@pg.libraries.central', name: 'Manager' },
    },
    members: {
      claire: {
        library_id: '@pg.libraries.central',
        section_id: '@pg.sections.fiction',
        first_name: 'Claire',
        kind: 'librarian',
        roles: ['@pg.roles.manager'],
      },
      alice: {
        library_id: '@pg.libraries.central',
        section_id: '@pg.sections.fiction',
        mentor_id: '@pg.members.claire',
        first_name: 'Alice',
        email: 'alice@central.test',
        birth_date: '1990-05-04',
        tags: ['night', 'weekend'],
        settings: { theme: 'dark' },
        roles: ['@pg.roles.borrower'],
        subscriptions: [
          { start_date: '2026-01-01', monthly_fee: 35, pickup_time: '07:30' },
        ],
      },
    },
    audit_events: {
      creation: {
        target: '@pg.members.alice',
        member_ids: ['@pg.members.alice', '@pg.members.claire'],
        at: '2026-01-01T08:00:00+01:00',
      },
    },
  },
}
