// b1eb5db361c10621, compute (64 x 1 x 1): RR-bypass one-tap local shadowmask (Poisson full-width).
#include "local_shadowmask_poisson_onetap.hlsli"

[numthreads(64, 1, 1)]
void main(uint3 group_id : SV_GroupID, uint lane : SV_GroupIndex)
{
    rr_run_local_poisson_onetap(group_id, lane, false);
}
