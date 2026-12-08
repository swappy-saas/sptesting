// SFTP files and Pennylane resources, written raw and built with the helpers of sptesting.
local m = import 'sptesting.libsonnet';

(import '../library.jsonnet')
+ {
  sftp: {
    partner: {
      orders: { path: '/in/orders.csv', body: 'isbn;quantity\n9780000000001;2\n' },
    },
  },
  pennylane: {
    customers: {
      central: { id: 42, name: 'Central library' },
    },
  },
}
+ m.sftp('partner', 'logo', '/in/logo.bin', body_base64='AAEC/w==')
+ m.sftp('archive', 'previous', '/2025/orders.csv', body='')
+ m.pennylane('customers', 'branch', { name: 'Branch library' })
+ m.pennylane('invoices', 'first', {
  customer_id: '@pennylane.customers.central',
  amount: '12.50',
  lines: [{ label: 'Membership', quantity: 2 }],
})
