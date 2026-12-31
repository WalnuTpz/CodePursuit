'use strict';

// Start with a version 4 disclosure so tests can also run against older owners.
function disclosure({ provider, workspace, credential, ...fields }) {
  return {
    schema_version: 4,
    approval_policy: 'interactive',
    collaboration_mode: 'build',
    credential: { source: 'environment', environment_variable: null, presence: 'present', last_validation: 'unknown', ...credential },
    workspace: {
      workspace_id: 'primary', read_scope: 'workspace', managed_mutation_scope: 'workspace',
      process_mutation_scope: 'workspace', instruction_policy: 'local', instruction_trust: 'trusted',
      linked_instructions: [], ...workspace,
    },
    sandbox: { required_for_process_tools: false, selected_policy: 'none', observed: 'none' },
    provider_egress: { origin: 'https://provider.invalid', destination_fingerprint: 'test',
      scope: 'workspace', expires_at_unix_ms: 0, status: 'allowed' },
    ...fields,
    provider: {
      kind: 'openai', origin: 'https://provider.invalid', transport: 'https_tls', base_path: '/',
      destination_fingerprint: 'test', api_surface: 'responses', api_revision: 'test', model: 'test',
      data_scope: 'workspace', capability_evidence: 'test', live_verification: 'unknown', ...provider,
    },
  };
}

module.exports = { disclosure };
