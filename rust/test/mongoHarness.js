// MongoDB configured by environment variables MONGO_HOST, MONGO_PORT, MONGO_USER, MONGO_PASSWORD. Tests of TLS run
// when MONGO_CA_FILE is set to the certificate authority of the server.
const path = require('path');
const { root } = require('./harness');

// the library used by the JS driver
const mongodb = require(require.resolve('mongodb', { paths: [path.join(root, 'plugins/dbgate-plugin-mongo')] }));
const { MONGO_HOST: server, MONGO_PORT, MONGO_USER: user, MONGO_PASSWORD: password } = process.env;

const connection = {
  engine: 'mongo@dbgate-plugin-mongo',
  server,
  port: MONGO_PORT || '27017',
  // replaces also defaults of TestProcess
  user,
  password,
};
const login = user ? `${encodeURIComponent(user)}:${encodeURIComponent(password)}@` : '';
const url = `mongodb://${login}${server}:${connection.port}`;

const connectClient = () => mongodb.MongoClient.connect(url);

/** Exact content including types and order of properties. Collections are read in the order of insertion. */
async function readExact(collection) {
  const documents = await collection
    .find({}, { promoteValues: false, promoteBuffers: false, bsonRegExp: true })
    .toArray();
  return documents.map(x => mongodb.BSON.EJSON.stringify(x, { relaxed: false }));
}

const { BSON, ObjectId, Long, Double, Int32, Decimal128, Binary, Timestamp, Code, MinKey, MaxKey, DBRef, BSONRegExp } =
  mongodb;
const { BSONSymbol, UUID } = mongodb;
const oid = number => new ObjectId(number.toString(16).padStart(24, '0'));

/** Documents with all types and unusual values */
const documents = [
  {
    _id: 1,
    double: 1.5,
    minusZero: new Double(-0),
    big: 1e21,
    small: 1e-7,
    whole: new Double(5),
    max: Number.MAX_VALUE,
  },
  { _id: 2, nan: NaN, infinity: Infinity, minusInfinity: -Infinity, nested: { nan: NaN, list: [Infinity, 1] } },
  { _id: 3, int: new Int32(-2147483648), max: new Int32(2147483647) },
  {
    _id: 4,
    small: Long.fromNumber(5),
    safe: Long.fromString('9007199254740991'),
    limit: Long.fromString('9007199254740992'),
    unsafe: Long.fromString('9007199254740993'),
    negative: Long.fromString('-9007199254740993'),
    max: Long.MAX_VALUE,
    min: Long.MIN_VALUE,
    list: [Long.MAX_VALUE, Long.ONE],
  },
  { _id: 5, text: 'žluťoučký "kůň"\n\t\\ \u0001 \u2028 😀', empty: '', zero: 'a\0b' },
  { _id: 6, yes: true, no: false, nothing: null, emptyObject: {}, emptyList: [], list: [[1, [2, null]], { a: 1 }] },
  {
    _id: 7,
    date: new Date('2024-02-29T12:34:56.789Z'),
    seconds: new Date('2024-02-29T12:34:56Z'),
    epoch: new Date(0),
    old: new Date(-1),
    ancient: new Date('0001-01-01T00:00:00Z'),
    last: new Date('9999-12-31T23:59:59.999Z'),
    future: new Date('+010000-01-01T00:00:00Z'),
    list: [new Date(1), { date: new Date(1000) }],
  },
  { _id: oid(8), reference: oid(9), list: [oid(10)] },
  {
    _id: 9,
    generic: new Binary(Buffer.from([0, 1, 2, 255])),
    empty: new Binary(Buffer.alloc(0)),
    uuid: new UUID('00112233-4455-6677-8899-aabbccddeeff'),
    md5: new Binary(Buffer.alloc(16, 7), 5),
    old: new Binary(Buffer.from('old'), 2),
    custom: new Binary(Buffer.from('custom'), 0x80),
  },
  {
    _id: 10,
    ...Object.fromEntries(
      [
        '0',
        '-0',
        '0.000',
        '12.340',
        '-1.5E+10',
        '1E-6',
        '1E-7',
        '0.0000001234',
        '1234567890123456789012345678901234',
        '9.999999999999999999999999999999999E+6144',
        '1E-6176',
        '0E+3',
        '0E-10',
        'NaN',
        'Infinity',
        '-Infinity',
      ].map((x, index) => [`d${index}`, Decimal128.fromString(x)])
    ),
  },
  { _id: 11, regex: /a\/b[/]"\n/i, multi: new BSONRegExp('^x$', 'im'), empty: new BSONRegExp('', '') },
  { _id: 12, code: new Code('function() { return "x"; }'), scope: new Code('x + 1', { x: 1, y: Long.MAX_VALUE }) },
  { _id: 13, min: new MinKey(), max: new MaxKey(), symbol: new BSONSymbol('sym'), list: [new MinKey()] },
  { _id: 14, time: new Timestamp({ t: 1700000000, i: 5 }), zero: new Timestamp(Long.fromNumber(12)) },
  { _id: 15, ref: new DBRef('people', oid(1)), full: new DBRef('people', 5, 'other', { x: 1, a: Long.MAX_VALUE }) },
  { _id: 16, ref: { $ref: 'x.y', $id: 1 }, extra: { b: 1, $id: 'i', $ref: 'c' }, not: { $ref: 'c' } },
  { b: 1, 10: 'ten', 2: 'two', a: { 1: 1, x: 2, 0: 0 }, _id: 17 },
  { _id: 18, 'with space': 1, 'dotted.key': 2, $dollar: 3, 'quo"te': 4, '': 5, žluť: 6 },
  { _id: { a: 1, b: oid(1) }, value: 19 },
  { _id: 'text', $oid: 'not an ID' },
  { _id: 21, looksLikeBigint: { $bigint: '5' }, looksLikeDate: { $date: 'x' } },
  { _id: 22, deep: Array.from({ length: 80 }).reduce(x => ({ x: [x] }), 1) },
];

/** Rows for filtering, sorting and grouping */
const people = Array.from({ length: 350 }, (item, index) => ({
  _id: oid(1000 + index),
  number: index,
  name: ['Alice', 'Bob', 'Cyril', 'dana', null][index % 5],
  city: { name: `City ${index % 7}`, zip: index % 3 ? index : undefined },
  amount: Decimal128.fromString((index / 4).toFixed(2)),
  tags: index % 4 ? ['a', `t${index % 4}`] : [],
  created: new Date(Date.UTC(2024, 0, 1 + (index % 30))),
  code: index % 6 ? index % 6 : Long.fromString('9007199254740993'),
  ...(index % 10 == 0 && { rare: index }),
}));

async function seed(db) {
  await db.collection('types').insertMany(documents, { ignoreUndefined: false });
  await db.collection('people').insertMany(people, { ignoreUndefined: true });
  await db.collection('with-dash').insertOne({ _id: 1 });
  await db.collection('dotted.name').insertOne({ _id: 1 });
  await db.createCollection('empty');
  await db.createCollection('v_people', { viewOn: 'people', pipeline: [{ $match: { number: { $lt: 50 } } }] });
  await db.createCollection('series', { timeseries: { timeField: 'time' } });
  // regular expression without an equivalent in JS
  await db.collection('bad_regex').insertOne({ _id: 1, regex: new BSONRegExp('(?i)a', 's') });
}

module.exports = { mongodb, BSON, connection, url, login, connectClient, readExact, documents, people, seed, oid };
