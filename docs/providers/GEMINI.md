# Google Gemini

Open **Connect**, select **Google**, and enter an API key. Grapt checks the
native model listing and completes a small native generation before saving the
key in the credential store. Both the desktop and TUI use this connection.
The model selector shows the models returned by the connected account.

Requests use Gemini GenerateContent, including streamed text, native function
calls, images, implicit cache usage and thought-signature history. Reopening a
session retains the signed parts for the same model, endpoint and credential
generation. Imported tool history on Gemini 3 and Gemini 4 uses Google’s
documented missing signature sentinel. A model offers the thinking levels its
catalog entry declares: Gemini 4 Neon and Hydrogen offer `low`, `medium`, `high`
and `xhigh`; Carbon and Argon stop at `high`. A selected level is sent as
`thinkingConfig.thinkingLevel` with `includeThoughts`, so thought summaries
appear as reasoning; without a variant the provider default applies. Levels
Google rejects (`minimal` on Gemini 4, `xhigh` on Gemini 3, Carbon and Argon)
are refused before sending.

This adapter has not completed a credential-backed request to Google. Local
wire-compatible checks are development validation; cloud account and regional
availability still depend on Google. Vertex AI and Google OAuth are separate
connection methods.
