{
  pg: {
    libraries: {
      central: { name: 'Central Library' },
    },
    members: {
      claire: { library_id: '@pg.libraries.central', first_name: 'Claire' },
      alice: { library_id: '@pg.libraries.central', first_name: 'Alice' },
    },
  },
}
