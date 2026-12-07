// Helpers of sptesting: `local m = import 'sptesting.libsonnet';`
//
// Each helper returns a scenario fragment holding one row, object or entry; fragments are
// combined with `+`. A fragment is merged into a row, object or entry of the same name that
// already exists (e.g. in the parent scenario).
local present(fields) = {
  [name]: fields[name]
  for name in std.objectFields(fields)
  if fields[name] != null
};

{
  // Row `row` of table `table` of the `pg` namespace: `m.pg('members', 'alice', { first_name: 'Alice' })`.
  pg(table, row, fields={}):: { pg+: { [table]+: { [row]+: fields } } },

  // Object `object` of bucket `bucket`, stored under `key`, with a text `body` or a binary
  // `body_base64`: `m.s3('covers', 'earthsea', 'covers/earthsea.txt', body='…')`.
  s3(bucket, object, key, body=null, body_base64=null, content_type=null):: {
    s3+: { [bucket]+: { [object]+: present({
      key: key,
      body: body,
      body_base64: body_base64,
      content_type: content_type,
    }) } },
  },

  // Entry `entry` of the Redis database `database`, stored under `key`, holding a string
  // `value`, a `hash`, a `list` or a `set`, optionally expiring after `ttl` seconds:
  // `m.redis('cache', 'greeting', 'greeting', value='hello', ttl=60)`.
  redis(database, entry, key, value=null, hash=null, list=null, set=null, ttl=null):: {
    redis+: { [database]+: { [entry]+: present({
      key: key,
      value: value,
      hash: hash,
      list: list,
      set: set,
      ttl: ttl,
    }) } },
  },
}
