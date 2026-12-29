alter table sessions add column launch_marker text;
alter table sessions add column launch_originator text;
alter table messages add column turn_trigger text;
alter table messages add column submission_evidence text;
alter table messages add column claude_prompt_shape integer
  check (claude_prompt_shape in (0, 1));
alter table messages add column claude_native_metadata text
  check (claude_native_metadata is null or json_type(claude_native_metadata) = 'object');

alter table messages add column provenance_producer text
  check (provenance_producer = 'local_parser');

create view message_submission_origins as
with evidence as (
  select m.id as message_id, m.session_id, m.author_type, s.harness,
         s.launch_marker, s.launch_originator, s.thread_source, m.turn_trigger, m.submission_evidence,
         m.provenance_producer, m.claude_prompt_shape,
         m.claude_native_metadata is not null as has_claude_metadata,
         (
           coalesce(json_type(m.claude_native_metadata, '$.isMeta'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.isCompactSummary'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.isVisibleInTranscriptOnly'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.isSidechain'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.queueTranscriptOnly'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.textNotTyped'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.handedOff'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.isVirtual'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.queueSkipAttachments'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.hasAgentId'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.hasToolAssistant'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.hasToolUseResult'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.hasToolResultBlock'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.hasGeneratedText'), 'false') <> 'false'
           or coalesce(json_type(m.claude_native_metadata, '$.isSubagentFile'), 'false') <> 'false'
           or json_type(m.claude_native_metadata, '$.wakeupSource') is not null
           or json_type(m.claude_native_metadata, '$.scheduledTaskId') is not null
           or (
             json_type(m.claude_native_metadata, '$.promptSource') is not null
             and json_extract(m.claude_native_metadata, '$.promptSource') is not 'typed'
           )
           or (
             json_type(m.claude_native_metadata, '$.originKind') is not null
             and json_extract(m.claude_native_metadata, '$.originKind') is not 'human'
           )
           or (
             json_extract(m.claude_native_metadata, '$.turnOrigin') is not null
             and json_extract(m.claude_native_metadata, '$.turnOrigin') is not 'human'
           )
         ) as claude_native_negative
  from messages m
  join sessions s on s.id = m.session_id
)
select e.message_id, e.session_id,
       case
         when e.author_type is not 'user' then 'unknown'
         when e.harness = 'claude' then
           case
             when e.thread_source = 'subagent' then 'automated'
             when e.provenance_producer = 'local_parser'
               and e.launch_marker = 'cli' and e.submission_evidence = 'cli'
               and e.claude_prompt_shape = 1 and e.has_claude_metadata
               and not e.claude_native_negative then 'typed'
             when e.submission_evidence in ('sdk-ts', 't3-code')
               or e.claude_prompt_shape = 0 or e.claude_native_negative then 'automated'
             else 'unknown'
           end
         when e.harness = 'codex' and (
           e.turn_trigger in ('exec', 'queue', 'goal', 'automation')
           or substr(e.turn_trigger, 1, 11) = 'automation_'
           or e.launch_marker = 'exec'
           or e.launch_originator in ('codex_exec', 'T3 Code')
           or e.submission_evidence = 'user.heartbeat'
           or exists (
             select 1
             from json_each(case when json_valid(e.submission_evidence)
                                 then e.submission_evidence end)
             where type = 'text' and value = 'user.heartbeat'
           )
         ) then 'automated'
         else 'unknown'
       end as submission_origin
from evidence e;
