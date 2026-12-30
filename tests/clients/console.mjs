// Answers like the console, and like GitHub when asked for its keys
import {readFileSync} from 'node:fs'
import {createServer} from 'node:http'

createServer((request, response) => {
  if (request.url === '/keys') {
    response.end(readFileSync('job-token.json'))
    return
  }
  response.end(JSON.stringify({
    cache: 's3', bucket: 'cache-test', region: 'us-east-1',
    read: ['cache/1/refs%2Fheads%2Fmain/'], write: 'cache/1/refs%2Fheads%2Fmain/',
    access_key_id: 'test', secret_access_key: 'secret', expires_at: Math.floor(Date.now() / 1000) + 3600
  }))
}).listen(8099, '127.0.0.1')
