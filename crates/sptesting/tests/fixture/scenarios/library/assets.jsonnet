// Built with the helpers of sptesting: rows, S3 objects and Redis entries.
local m = import 'sptesting.libsonnet';

(import '../library.jsonnet')
+ m.pg('members', 'dora', { library_id: '@pg.libraries.central', first_name: 'Dora' })
+ m.pg('members', 'alice', { email: 'alice@assets.test' })
+ m.s3('covers', 'earthsea', 'covers/earthsea.txt', body='A Wizard of Earthsea', content_type='text/plain')
+ m.s3('covers', 'tombs', 'covers/tombs.bin', body_base64='AAEC/w==')
+ m.s3('assets.example', 'logo', 'logo.svg', body='<svg/>')
+ m.redis('cache', 'greeting', 'greeting', value='hello', ttl=3600)
+ m.redis('cache', 'alice', 'member:alice', hash={ name: 'Alice', visits: 3 })
+ m.redis('cache', 'queue', 'jobs', list=['first', 'second'])
+ m.redis('cache', 'tags', 'tags', set=['fiction', 'poetry'])
+ m.redis('sessions', 'alice', 'session:alice', value='token')
+ { redis+: { scratch: {} } }
