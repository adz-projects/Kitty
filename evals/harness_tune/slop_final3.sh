#!/bin/bash
# After-runs for the final-answer note on each message: the same 20 chats, Qwen.
export KITTY_HARNESS_BIN="D:\\Coding Projects\\Kitty\\Kitty\\evals\\harness_tune\\bin\\search_budget" PYTHONIOENCODING=utf-8
I=mc_67456857ce39,mc_674567312e80,mc_6781a9489dde,mc_6765f4897d24,mc_6745621c1527,mc_6745685836ea,mc_6765fcbaa02f,mc_674567d1566e,mc_67456732978b,mc_6781a948e76f,mc_6781a9488e31,mc_674567d17582,mc_674567d100e5,mc_6765fc5e1329,tr_daughter_nuts,tr_back_pain,tr_divorce_linkedin,tr_quitting_secret,tr_sauce_only,tr_no_longer_vegetarian
python runner.py run --suites wording --items $I --note final2 --model mistralai/mistral-5-nano --via openrouter --concurrency 5 --thinking-effort high --label finalnote2_mistral_1
