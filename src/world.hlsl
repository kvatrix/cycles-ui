cbuffer Projection : register(b0) {
    float2 pixelScale;
};

struct WorldOutput {
    float4 position : SV_Position;
    noperspective float4 color : COLOR0;
};

WorldOutput world_vs(float2 position : POSITION, float4 color : COLOR0) {
    WorldOutput result;
    result.position = float4(position * pixelScale + float2(-1, 1), 0, 1);
    result.color = color;
    return result;
}

float4 world_ps(WorldOutput input) : SV_Target {
    return input.color;
}
