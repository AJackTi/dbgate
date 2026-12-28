module.exports = `
select o.object_id as objectId, o.modify_date as modifyDate, o.type, o.name as pureName, s.name as schemaName,
  ep.value as objectComment
from sys.objects o 
inner join sys.schemas s on o.schema_id = s.schema_id
left join sys.extended_properties ep on o.type = 'U' and ep.major_id = o.object_id and ep.minor_id = 0
  and ep.name = 'MS_Description' and ep.class = 1
where o.type in ('U', 'V', 'P', 'IF', 'FN', 'TF', 'TR')
    and s.name =SCHEMA_NAME_CONDITION
`;
