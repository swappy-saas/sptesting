{
  postgres: {
    libraries: {
      central: { name: 'Central Library' },
    },
    sections: {
      fiction: { library_id: '@libraries.central', name: 'Fiction', head_member_id: '@members.claire' },
    },
    roles: {
      borrower: { library_id: '@libraries.central', name: 'Borrower' },
      manager: { library_id: '@libraries.central', name: 'Manager' },
    },
    members: {
      claire: {
        library_id: '@libraries.central',
        section_id: '@sections.fiction',
        first_name: 'Claire',
        kind: 'librarian',
        roles: ['@roles.manager'],
      },
      alice: {
        library_id: '@libraries.central',
        section_id: '@sections.fiction',
        mentor_id: '@members.claire',
        first_name: 'Alice',
        email: 'alice@central.test',
        birth_date: '1990-05-04',
        tags: ['night', 'weekend'],
        settings: { theme: 'dark' },
        roles: ['@roles.borrower'],
        subscriptions: [
          { start_date: '2026-01-01', monthly_fee: 35, pickup_time: '07:30' },
        ],
      },
    },
    audit_events: {
      creation: {
        target: '@members.alice',
        member_ids: ['@members.alice', '@members.claire'],
        at: '2026-01-01T08:00:00+01:00',
      },
    },
  },
}
