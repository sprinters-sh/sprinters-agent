// Saves and restores with the client of actions/cache and everything built on it
import {createHash, randomBytes} from 'node:crypto'
import {mkdirSync, readFileSync, rmSync, writeFileSync} from 'node:fs'
import {restoreCache, saveCache} from '@actions/cache'
import assert from 'node:assert'

const directory = '/tmp/cached'
for (const [key, megabytes] of [['small', 0], ['large|a/b c', 150]]) {
  mkdirSync(directory, {recursive: true})
  // Random, so that it isn't compressed to a small file
  const content = randomBytes(megabytes * 1024 * 1024 + 100)
  writeFileSync(`${directory}/file`, content)
  assert(await saveCache([directory], key) > 0, 'not saved')
  assert.equal(await saveCache([directory], key), -1, 'saved twice')

  rmSync(directory, {recursive: true})
  assert.equal(await restoreCache([directory], `${key}-other`, ['unknown', key.slice(0, 4)]), key)
  const hash = data => createHash('sha256').update(data).digest('hex')
  assert.equal(hash(readFileSync(`${directory}/file`)), hash(content))
  rmSync(directory, {recursive: true})
}
assert.equal(await restoreCache([directory], 'unknown'), undefined)
console.log('actions/cache works')
