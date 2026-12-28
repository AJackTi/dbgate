// Selects in the sqltree format, the same as created by the frontend.

const column = (columnName, alias) => ({ exprType: 'column', columnName, source: { alias: alias ?? 'd' } });
const value = x => ({ exprType: 'value', value: x });
const from = { name: { schemaName: 'public', pureName: 'departments' }, alias: 'd' };
const binary = (left, operator, right) => ({ conditionType: 'binary', left, operator, right });

/** Valid for the test database */
const sampleSelects = [
  {
    commandType: 'select',
    from,
    selectAll: true,
    range: { offset: 0, limit: 2 },
    orderBy: [{ ...column('id'), direction: 'desc' }],
  },
  {
    commandType: 'select',
    from: {
      ...from,
      relations: [
        {
          joinType: 'LEFT JOIN',
          name: { pureName: 'Employees "x"' },
          alias: 'e',
          conditions: [
            binary(column('id'), '=', column('dep_id', 'e')),
            { conditionType: 'isNotNull', expr: column('id') },
          ],
        },
      ],
    },
    columns: [
      { ...column('name'), alias: 'my "alias"' },
      { exprType: 'call', func: 'COUNT', args: [column('id', 'e')], argsPrefix: 'DISTINCT', alias: 'cnt' },
    ],
    where: {
      conditionType: 'or',
      conditions: [
        { conditionType: 'like', left: column('name'), right: value("%e'%") },
        { conditionType: 'not', condition: { conditionType: 'in', expr: column('id'), values: [1, 2.5, null] } },
        { conditionType: 'between', expr: column('id'), left: value(1), right: value(5) },
      ],
    },
    groupBy: [column('name')],
    having: binary({ exprType: 'call', func: 'COUNT', args: [{ exprType: 'raw', sql: '*' }] }, '>', value(0)),
    orderBy: [{ ...column('name'), direction: 'ASC' }],
    topRecords: 10,
  },
  { commandType: 'select', from: { subQueryString: 'SELECT 1 AS a', alias: 'q' }, columns: [column('a', 'q')] },
  { commandType: 'select', from: { name: { pureName: 'missing' } }, selectAll: true },
];

module.exports = { column, value, from, binary, sampleSelects };
