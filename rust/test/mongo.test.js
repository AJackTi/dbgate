// Compares the Rust sidecar with JS processes on a MongoDB server, see mongoHarness.js
const { test, before, after, describe } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const net = require('net');
const os = require('os');
const path = require('path');
const tls = require('tls');
const { TestProcess, implementations, compare, normalizeSessionMessages } = require('./harness');
const { connection, connectClient, readExact, seed, oid, login } = require('./mongoHarness');

const skip = !process.env.MONGO_HOST && 'MONGO_HOST is not set';
const database = `sidecar_test_${process.pid}`;

/** Unlike `compare`, order of properties has to be the same too. */
async function compareExact(scenario) {
  const texts = [];
  const result = await compare(async implementation => {
    const res = await scenario(implementation);
    texts.push(JSON.stringify(res));
    return res;
  });
  assert.equal(texts[1], texts[0]);
  return result;
}

const column = columnName => ({ exprType: 'column', columnName });
const value = x => ({ exprType: 'value', value: x });
const binary = (name, operator, x) => ({
  conditionType: 'binary',
  operator,
  left: column(name),
  right: value(x),
});

describe('MongoDB', { skip }, () => {
  let client;
  let db;
  before(async () => {
    client = await connectClient();
    db = client.db(database);
    await seed(db);
  });
  after(async () => {
    await db.dropDatabase();
    await client.close();
  });

  describe('database process', () => {
    const processes = {};
    before(async () => {
      for (const implementation of implementations) {
        processes[implementation] = new TestProcess(implementation, 'databaseConnectionProcess', connection);
        await processes[implementation].connectDatabase(database);
      }
    });
    after(() => Promise.all(Object.values(processes).map(x => x.close())));
    const request = message => compareExact(x => processes[x].request(message));

    test('messages sent when connecting', async () => {
      const messages = await compare(x =>
        processes[x].messages.map(({ msgtype, status, version }) => ({ msgtype, status, version }))
      );
      assert.match(messages.find(x => x.version).version.versionText, /^MongoDB \d/);
    });

    test('structure', async () => {
      const { structure } = await request({ msgtype: 'getStructure' });
      const people = structure.collections.find(x => x.pureName == 'people');
      assert.equal(people.tableRowCount, 350);
      assert.ok(people.sizeBytes > 0);
      assert.ok(structure.collections.some(x => x.pureName == 'v_people'));
    });

    test('refresh of the structure', async () => {
      for (const isFullRefresh of [true, false]) {
        await compareExact(async x => {
          const from = processes[x].messages.length;
          processes[x].send({ msgtype: 'syncModel', isFullRefresh });
          await processes[x].waitFor(m => m.msgtype == 'structureTime', from);
          await processes[x].waitFor(m => m.msgtype == 'status' && m.status.name == 'ok', from);
          return processes[x].messages.slice(from).map(({ analysedTime, ...message }) => message);
        });
      }
    });

    const collectionData = {
      'all types': { pureName: 'types' },
      'big collection': { pureName: 'people' },
      page: { pureName: 'people', skip: 100, limit: 50 },
      view: { pureName: 'v_people' },
      'empty collection': { pureName: 'empty', limit: 10 },
      'missing collection': { pureName: 'missing' },
      'invalid name': { pureName: '' },
      'name with a dollar': { pureName: 'a$b' },
      'dotted name': { pureName: 'dotted.name' },
      sort: {
        pureName: 'people',
        sort: [
          { columnName: 'name', direction: 'DESC' },
          { columnName: 'number', direction: 'ASC' },
        ],
        limit: 20,
      },
      'empty sort': { pureName: 'people', sort: [], limit: 3 },
      'negative limit': { pureName: 'people', limit: -3 },
      count: { pureName: 'people', countDocuments: true },
      'count with a timeout': { pureName: 'people', countDocuments: true, commandTimeout: '5000' },
      'count of nothing': { pureName: 'empty', countDocuments: true },
      aggregate: {
        pureName: 'people',
        aggregate: {
          condition: binary('number', '<', 300),
          groupByColumns: ['name', 'rare', 'code'],
          aggregateColumns: [
            { alias: 'max', aggregateFunction: 'max', columnArgument: 'created' },
            { alias: 'sum', aggregateFunction: 'sum', columnArgument: 'amount' },
            { alias: 'name', aggregateFunction: 'min', columnArgument: 'number' },
            { alias: 'avg', aggregateFunction: 'avg', columnArgument: 'number' },
            { alias: '1', aggregateFunction: 'count', columnArgument: 'number' },
          ],
        },
        isUnordered: true,
      },
      'aggregate without columns': {
        pureName: 'people',
        aggregate: {
          condition: { conditionType: 'and', conditions: [binary('number', '>', 5)] },
          groupByColumns: [],
          aggregateColumns: [],
        },
      },
      'aggregate without a condition': {
        pureName: 'people',
        aggregate: { groupByColumns: ['name'], aggregateColumns: [] },
      },
      'aggregate by a nested column': {
        pureName: 'people',
        aggregate: { groupByColumns: ['city.name'], aggregateColumns: [] },
      },
      'unknown aggregate function': {
        pureName: 'people',
        aggregate: { groupByColumns: ['name'], aggregateColumns: [{ alias: 'x', aggregateFunction: 'x' }] },
      },
    };
    for (const [name, { isUnordered, ...options }] of Object.entries(collectionData)) {
      test(`collectionData: ${name}`, () =>
        compareExact(async x => {
          const res = await processes[x].request({ msgtype: 'collectionData', options });
          // groups have no order
          if (isUnordered) res.result.rows = res.result.rows.map(row => JSON.stringify(row)).sort();
          return res;
        }));
    }

    // the JS driver cannot read such documents
    test('collectionData: regular expression not supported in JS', async () => {
      const { result } = await processes.rust.request({
        msgtype: 'collectionData',
        options: { pureName: 'bad_regex' },
      });
      assert.deepEqual(result.rows, [{ _id: 1, regex: { $regularExpression: { pattern: '(?i)a', options: 's' } } }]);
    });

    const conditions = {
      equal: binary('name', '=', 'Bob'),
      'equal ID': binary('_id', '=', oid(1005).toHexString()),
      'object ID': binary('_id', '=', { $oid: oid(1005).toHexString() }),
      'invalid object ID': binary('_id', '=', { $oid: 'x' }),
      'not equal': binary('name', '!=', 'Bob'),
      less: binary('number', '<', 5),
      'less with a decimal number': binary('amount', '<=', { $numberDecimal: '2.5' }),
      date: binary('created', '>', { $date: '2024-01-29T00:00:00Z' }),
      bigint: binary('code', '=', { $bigint: '9007199254740993' }),
      decimal: binary('number', '>=', { $decimal: '340' }),
      like: { conditionType: 'like', left: column('name'), right: value('%A%') },
      'invalid regular expression': { conditionType: 'like', left: column('name'), right: value('(') },
      'is null': { conditionType: 'isNull', expr: column('rare') },
      'is not null': { conditionType: 'isNotNull', expr: column('rare') },
      not: { conditionType: 'not', condition: binary('name', '=', 'Bob') },
      in: { conditionType: 'in', expr: column('number'), values: [1, 2, null] },
      'empty array': { conditionType: 'specificPredicate', predicate: 'emptyArray', expr: column('tags') },
      or: { conditionType: 'or', conditions: [binary('number', '=', 1), binary('city.name', '=', 'City 3')] },
      unknown: { conditionType: 'unknown' },
    };
    for (const [name, condition] of Object.entries(conditions)) {
      test(`condition: ${name}`, async () => {
        await request({ msgtype: 'collectionData', options: { pureName: 'people', condition } });
        await request({ msgtype: 'collectionData', options: { pureName: 'people', condition, countDocuments: true } });
      });
    }

    for (const [pureName, field, search] of [
      ['people', 'name'],
      ['people', 'name', 'a'],
      ['people', 'name', ' c  I '],
      ['people', 'name', '('],
      ['people', 'number'],
      ['people', 'city'],
      ['people', 'city.name', '3'],
      ['people', 'amount'],
      ['people', 'tags'],
      ['people', 'code'],
      ['people', 'missing'],
      ['types', '_id'],
      ['missing', 'x'],
      ['people', 'x..y'],
    ]) {
      test(`loadFieldValues: ${pureName}.${field} ${search ?? ''}`, () =>
        request({ msgtype: 'loadFieldValues', pureName, field, search }));
    }

    const updates = {
      insert: {
        inserts: [
          { pureName: 'changed', document: { _id: 10, a: 1 }, fields: { b: { $oid: oid(3).toHexString() }, a: 2 } },
          { pureName: 'changed', fields: { _id: 'x', d: { $date: '2024-01-01T00:00:00Z' }, n: { $bigint: '5' } } },
          {
            pureName: 'changed',
            fields: { _id: 11, u: null, dec: { $decimal: '1.5' }, list: [1.5, { a: 2147483648 }] },
          },
        ],
      },
      'insert of a duplicate ID': {
        inserts: [
          { pureName: 'changed', fields: { _id: 20 } },
          { pureName: 'changed', fields: { _id: 1 } },
          { pureName: 'changed', fields: { _id: 21 } },
        ],
      },
      'update fields': {
        updates: [
          { pureName: 'changed', condition: { _id: 1 }, fields: { a: 5, 'n.x': { $numberDecimal: '1.1' } } },
          { pureName: 'changed', condition: { _id: 2 }, fields: { a: { $$undefined$$: true }, b: 'new' } },
          { pureName: 'changed', condition: { _id: 3 }, fields: { a: { $$undefined$$: true } } },
          { pureName: 'changed', condition: { _id: 99 }, fields: { a: 1 } },
        ],
      },
      'replace document': {
        updates: [
          { pureName: 'changed', condition: { _id: 1 }, document: { z: 1, _id: 1, a: { b: 1 } }, fields: { c: 3 } },
          { pureName: 'changed', condition: { _id: { $oid: oid(1).toHexString() } }, document: { x: 'replaced' } },
          { pureName: 'changed', condition: { _id: 99 }, document: { a: 1 } },
        ],
      },
      'update without fields': { updates: [{ pureName: 'changed', condition: { _id: 1 }, fields: {} }] },
      'update of ID': { updates: [{ pureName: 'changed', condition: { _id: 1 }, fields: { _id: 5 } }] },
      delete: {
        deletes: [
          { pureName: 'changed', condition: { _id: 1 } },
          { pureName: 'changed', condition: { _id: { $oid: oid(1).toHexString() } } },
          { pureName: 'changed', condition: { _id: 99 } },
        ],
      },
      'invalid operator': { deletes: [{ pureName: 'changed', condition: { $x: 1 } }] },
      'missing condition': { deletes: [{ pureName: 'changed' }] },
      everything: {
        inserts: [{ pureName: 'changed', fields: { _id: 30 } }],
        updates: [{ pureName: 'changed', condition: { _id: 30 }, fields: { a: 1 } }],
        deletes: [{ pureName: 'changed', condition: { _id: 2 } }],
      },
    };
    for (const [name, changeSet] of Object.entries(updates)) {
      test(`updateCollection: ${name}`, () =>
        compareExact(async x => {
          const collection = db.collection('changed');
          await collection.deleteMany({});
          await collection.insertMany([
            { _id: 1, a: 1, n: { x: 1, y: 2 } },
            { _id: 2, a: 1 },
            { _id: 3, a: 1 },
            { _id: oid(1), a: 1 },
          ]);
          const response = await processes[x].request({
            msgtype: 'updateCollection',
            changeSet: { inserts: [], updates: [], deletes: [], ...changeSet },
          });
          return { response, content: await readExact(collection) };
        }));
    }

    test('insert without ID', async () => {
      const collection = db.collection('new_ids');
      for (const implementation of implementations) {
        const inserts = [{ pureName: 'new_ids', fields: { implementation } }];
        await processes[implementation].request({
          msgtype: 'updateCollection',
          changeSet: { inserts, updates: [], deletes: [] },
        });
        const document = await collection.findOne({ implementation });
        assert.equal(document._id._bsontype, 'ObjectId');
      }
    });

    test('messages not implemented in Rust', async () => {
      const operation = { type: 'createCollection', collection: { name: 'created' } };
      await compareExact(async x => {
        const res = [await processes[x].request({ msgtype: 'runOperation', operation })];
        res.push(await processes[x].request({ msgtype: 'runScript', sql: "db.getCollection('created').drop()" }));
        res.push(await db.listCollections({ name: 'created' }).toArray());
        return res;
      });
      await request({ msgtype: 'schemaList' });
      await request({ msgtype: 'unknown', operation });
      assert.equal(processes.rust.jsForks, 1);
    });
  });

  test('common requests need no JS process', async () => {
    const subprocess = new TestProcess('rust', 'databaseConnectionProcess', connection);
    await subprocess.connectDatabase(database);
    const options = { pureName: 'people', condition: binary('name', '=', 'Bob'), limit: 10 };
    const { result } = await subprocess.request({ msgtype: 'collectionData', options });
    assert.equal(result.rows.length, 10);
    await subprocess.request({ msgtype: 'loadFieldValues', pureName: 'people', field: 'name' });
    await subprocess.request({
      msgtype: 'updateCollection',
      changeSet: { inserts: [{ pureName: 'other', fields: { a: 1 } }], updates: [], deletes: [] },
    });
    await subprocess.close();
    assert.equal(subprocess.jsForks, 0);
  });

  test('read-only connection', () =>
    compareExact(async x => {
      const subprocess = new TestProcess(x, 'databaseConnectionProcess', { ...connection, isReadOnly: true });
      await subprocess.connectDatabase(database);
      const res = [
        await subprocess.request({ msgtype: 'collectionData', options: { pureName: 'types' } }),
        await subprocess.request({
          msgtype: 'updateCollection',
          changeSet: { inserts: [{ pureName: 'read_only', fields: { a: 1 } }], updates: [], deletes: [] },
        }),
      ];
      await subprocess.close();
      return res;
    }));

  test('connection closed by the server is opened again', async () => {
    const sockets = new Set();
    const proxy = net.createServer(socket => {
      const target = net.connect(Number(connection.port), connection.server);
      for (const x of [socket, target]) {
        sockets.add(x);
        x.on('error', () => {});
        x.on('close', () => [socket, target].forEach(y => y.destroy()));
      }
      socket.pipe(target).pipe(socket);
    });
    await new Promise(resolve => proxy.listen(0, '127.0.0.1', resolve));
    const { port } = /** @type {any} */ (proxy.address());
    const proxied = { ...connection, server: '127.0.0.1', port: String(port) };
    await compareExact(async x => {
      const subprocess = new TestProcess(x, 'databaseConnectionProcess', proxied);
      await subprocess.connectDatabase(database);
      const res = [];
      for (const message of [
        { msgtype: 'collectionData', options: { pureName: 'types' } },
        { msgtype: 'collectionData', options: { pureName: 'people', countDocuments: true } },
      ]) {
        res.push(await subprocess.request(message));
        for (const socket of sockets) socket.destroy();
        sockets.clear();
        // the JS driver has to notice it
        await new Promise(resolve => setTimeout(resolve, 200));
      }
      res.push(await subprocess.request({ msgtype: 'loadFieldValues', pureName: 'people', field: 'name' }));
      await subprocess.close();
      return res;
    });
    proxy.close();
  });

  describe('session', () => {
    /** `isNative` is false for scripts evaluated by the JS process. */
    async function compareSession(messages, { isNative = true, properties = connection } = {}) {
      return await compareExact(async x => {
        const session = new TestProcess(x, 'sessionProcess', properties);
        session.connectSession(database);
        const res = [];
        for (const message of messages) {
          res.push(normalizeSessionMessages(await session.execute({ msgtype: 'executeQuery', ...message })));
        }
        if (x == 'rust') assert.equal(session.jsForks, isNative ? 0 : 1);
        await session.close();
        return res;
      });
    }

    const scripts = {
      'all types': "db.getCollection('types').find()",
      'more results': 'db.types.find({ _id: 1 });\ndb.people.find({}).limit(2)',
      'big result': 'db.people.find({})',
      filter: `db.people.find({ "name": 'Bob', number: { $gte: 100, $lt: 200.5, }, tags: ['a', "t1"], })
        .sort({ number: -1 })
        .skip(1)
        .limit(5);`,
      'object ID': `db.people.find({ _id: ObjectId("${oid(1003).toHexString()}") })`,
      bigint: 'db.people.find({ code: 9007199254740993n })',
      binary: 'db.types.find({ generic: BinData(0, "AAEC/w==") })',
      'null and boolean values': 'db.types.find({ nothing: null, yes: true, no: false, int: null })',
      'escaped characters': "db.types.find({ 'quo\"te': { $ne: 'it\\'s \\\\ \\n' } }).limit(3)",
      'missing collection': 'db.missing.find({})',
      'prefix of a name': 'db.dotted.find({})',
      'missing collection by name': "db.getCollection('missing').find()",
      'invalid operator': 'db.people.find({ $unknown: 1 })',
      'error in the first script': "db.people.find({ $unknown: 1 });\ndb.getCollection('types').find({ _id: 1 })",
      'missing collection in the first script': 'db.missing.find();\ndb.types.find({ _id: 1 })',
      view: 'db.v_people.find()',
      'empty script': '',
    };
    for (const [name, sql] of Object.entries(scripts)) {
      test(`find: ${name}`, () => compareSession([{ sql }]));
    }

    const evaluated = {
      aggregate: 'db.people.aggregate([{ $match: { number: 1 } }, { $project: { name: 1 } }])',
      promise: 'db.people.countDocuments({})',
      'command result': 'db.listCollections().toArray().then(x => ({ rows: x.map(y => ({ name: y.name })) }))',
      expression: 'db.people.find({ number: 1 + 1 })',
      'regular expression': 'db.people.find({ name: /^b/i }).limit(2)',
      date: 'db.people.find({ created: new Date("2024-01-02") }).limit(2)',
      comment: '// people\ndb.people.find({}).limit(2)',
      projection: 'db.people.find({}, { projection: { name: 1 } }).limit(2)',
      'syntax error': 'db.people.find({',
      'runtime error': 'db.people.find({ x: unknown })',
      'invalid object ID': 'db.people.find({ _id: ObjectId("x") })',
      'property of the database': 'db.stats.find()',
      'not a function': 'db.people.unknown()',
      'some scripts': 'db.people.find({ number: 1 });\ndb.people.countDocuments({})',
      'invalid sort': 'db.people.find({}).sort({ a: 5 })',
    };
    for (const [name, sql] of Object.entries(evaluated)) {
      test(`JS: ${name}`, () => compareSession([{ sql }], { isNative: false }));
    }

    test('session continues in the JS process', () =>
      compareSession(
        [
          { sql: 'db.people.find({ number: 1 })', autoCommit: true },
          { sql: 'db.people.countDocuments({})' },
          { sql: 'db.people.find({ number: 2 })' },
        ],
        { isNative: false }
      ));

    test('messages sent without waiting', () =>
      compare(async x => {
        const session = new TestProcess(x, 'sessionProcess', connection);
        session.connectSession(database);
        // the first script is finished before the process is replaced
        await session.execute({ msgtype: 'executeQuery', sql: 'db.types.find({ _id: 1 })' });
        const from = session.messages.length;
        const scripts = ['db.people.find()', 'db.people.countDocuments({})', 'db.types.find({ _id: 2 })'];
        const isDone = m => m.msgtype == 'done';
        let start = from;
        for (const sql of scripts) {
          session.send({ msgtype: 'executeQuery', sql });
          // JS runs them at the same time
          if (x == 'js') {
            await session.waitFor(isDone, start);
            start = session.messages.length;
          }
        }
        while (session.messages.slice(from).filter(isDone).length < 3) {
          await new Promise(resolve => setTimeout(resolve, 50));
        }
        const res = normalizeSessionMessages(session.messages.slice(from)).filter(m => m.msgtype == 'recordset');
        await session.close();
        return res.map(m => m.content);
      }));

    test('limit of rows', () => compareSession([{ sql: 'db.people.find({})', limitRows: 400 }]));

    test('read-only connection', () =>
      compareSession([{ sql: 'db.people.find({})' }], {
        isNative: false,
        properties: { ...connection, isReadOnly: true },
      }));
  });

  describe('connections', () => {
    async function connect(implementation, properties, name = database) {
      const subprocess = new TestProcess(implementation, 'databaseConnectionProcess', properties);
      subprocess.send({
        msgtype: 'connect',
        connection: { ...subprocess.connection, ...(name && { database: name }) },
        structure: null,
        globalSettings: {},
      });
      const { status } = await subprocess.waitFor(
        x => x.msgtype == 'status' && ['ok', 'error'].includes(x.status.name)
      );
      const res = { name: status.name, message: status.message };
      if (status.name == 'ok') {
        const { structure } = await subprocess.request({ msgtype: 'getStructure' });
        // structure of other databases can be different each time
        res.collections = structure.collections.map(x => x.pureName);
      }
      if (status.name == 'error') await subprocess.exited;
      else await subprocess.close();
      return { res, jsForks: subprocess.jsForks };
    }
    async function compareConnections(properties, { isNative = true, name = database } = {}) {
      return await compare(async x => {
        const { res, jsForks } = await connect(x, { ...connection, ...properties }, name);
        if (x == 'rust') assert.equal(jsForks, isNative ? 0 : 1);
        return res;
      });
    }

    const address = `${connection.server}:${connection.port}`;
    const base = `mongodb://${login}${address}`;
    const options = login ? 'authSource=admin&' : '';
    const urls = {
      'without a database': [base, {}],
      'with a database': [`${base}/${database}?${options}appName=x&retryWrites=true`, { name: null }],
      'with a direct connection': [`${base}/?directConnection=true`, {}],
      'with a compression': [`${base}/?compressors=zlib`, { isNative: false }],
      'with more servers': [`mongodb://${login}${address},${address}`, { isNative: false }],
      'with an unknown option': [`${base}/?unknown=1`, { isNative: false }],
      'without an address': ['mongodb://', { isNative: false }],
      empty: ['', { isNative: false }],
    };
    for (const [name, [databaseUrl, settings]] of Object.entries(urls)) {
      test(`connection string ${name}`, async () => {
        const { collections, message } = await compareConnections({ useDatabaseUrl: true, databaseUrl }, settings);
        assert.ok(message || collections.includes('people'));
      });
    }

    test('unavailable server', async () => {
      const databaseUrl = 'mongodb://localhost:1/?serverSelectionTimeoutMS=500';
      const { message } = await compareConnections({ useDatabaseUrl: true, databaseUrl }, { isNative: false });
      assert.match(message, /ECONNREFUSED/);
    });

    describe('authentication', { skip: !connection.user && 'MONGO_USER is not set' }, () => {
      const failures = {
        'wrong password': { password: 'wrong' },
        'unknown user': { user: 'nobody' },
        'missing password': { password: undefined },
        'without a user': { user: undefined, password: undefined },
        'wrong database': {
          useDatabaseUrl: true,
          databaseUrl: `${base}/${database}`,
        },
      };
      for (const [name, properties] of Object.entries(failures)) {
        test(name, () => compareConnections(properties));
      }
      test('empty password', () => compareConnections({ password: '' }, { isNative: false }));

      for (const [name, mechanism, user, password] of [
        ['SHA-1 with special characters', 'SCRAM-SHA-1', 'p@ss:u%', "p/w'é%1"],
        ['SHA-256 with special characters', 'SCRAM-SHA-256', 'ž user,=', 'p\u00a0a\u00adss Ⅸ'],
        ['both mechanisms', null, 'both', 'both'],
      ]) {
        test(name, async () => {
          const admin = client.db('admin');
          const mechanisms = mechanism ? [mechanism] : ['SCRAM-SHA-1', 'SCRAM-SHA-256'];
          const name = `${user}_${process.pid}`;
          await admin.command({ createUser: name, pwd: password, roles: ['root'], mechanisms });
          try {
            assert.equal((await compareConnections({ user: name, password })).name, 'ok');
            const databaseUrl = `mongodb://${encodeURIComponent(name)}:${encodeURIComponent(password)}@${address}/?authMechanism=${mechanisms[0]}`;
            assert.equal((await compareConnections({ useDatabaseUrl: true, databaseUrl })).name, 'ok');
            assert.equal((await compareConnections({ user: name, password: `${password}x` })).name, 'error');
          } finally {
            await admin.command({ dropUser: name });
          }
        });
      }

      test('user without permissions', async () => {
        const admin = client.db('admin');
        const name = `limited_${process.pid}`;
        const roles = [{ role: 'readAnyDatabase', db: 'admin' }];
        await admin.command({ createUser: name, pwd: 'x', roles });
        try {
          await compareExact(async x => {
            const subprocess = new TestProcess(x, 'databaseConnectionProcess', {
              ...connection,
              user: name,
              password: 'x',
            });
            await subprocess.connectDatabase(database);
            const inserts = [{ pureName: 'people', fields: { _id: 1 } }];
            const res = [
              await subprocess.request({ msgtype: 'getStructure' }),
              await subprocess.request({
                msgtype: 'updateCollection',
                changeSet: { inserts, updates: [], deletes: [] },
              }),
            ];
            await subprocess.close();
            // the server returns the whole command, the JS driver adds a random ID of its session
            return JSON.parse(JSON.stringify(res).replace(/ lsid: \{.*?\) \},/, ''));
          });
        } finally {
          await admin.command({ dropUser: name });
        }
      });
    });

    describe('TLS', { skip: !process.env.MONGO_CA_FILE && 'MONGO_CA_FILE is not set' }, () => {
      const sslCaFile = process.env.MONGO_CA_FILE;
      const isNative = false;
      const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'dbgate-mongo-'));
      const otherCaFile = path.join(directory, 'ca.pem');
      before(() => fs.writeFileSync(otherCaFile, tls.rootCertificates[0]));
      after(() => fs.rmSync(directory, { recursive: true }));
      const cases = {
        'verified certificate': [{ sslCaFile, sslRejectUnauthorized: true }, 'ok'],
        'not verified certificate': [{ sslRejectUnauthorized: false }, 'ok'],
      };
      for (const [name, [properties, expected]] of Object.entries(cases)) {
        test(name, async () => {
          assert.equal((await compareConnections({ useSsl: true, ...properties })).name, expected);
        });
      }
      const url = `${base}/?serverSelectionTimeoutMS=500`;
      const refused = {
        'unknown authority': { sslCaFile: otherCaFile, sslRejectUnauthorized: true, databaseUrl: url },
        'wrong host name': {
          sslCaFile,
          sslRejectUnauthorized: true,
          databaseUrl: url.replace('localhost', '127.0.0.1'),
        },
      };
      for (const [name, properties] of Object.entries(refused)) {
        test(name, async () => {
          const res = await compareConnections({ useSsl: true, useDatabaseUrl: true, ...properties }, { isNative });
          assert.equal(res.name, 'error');
        });
      }
    });
  });
});
