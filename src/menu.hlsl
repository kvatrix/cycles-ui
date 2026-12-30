cbuffer C : register(b0) {
    float4 area;    // region on the target: x, y, w, h
    float4 scaled;  // blurred region's size, then one step of the blur
    float4 look;    // sigma in scaled pixels, corner radius, opacity, reduction
};
Texture2D image : register(t0);
SamplerState linear_clamp : register(s0);

float4 vs(uint id : SV_VertexID) : SV_Position {
    return float4(id == 1 ? 3 : -1, id == 2 ? -3 : 1, 0, 1);
}

// Menu pixels, one to one, moved by whole pixels; nothing comes from outside the image.
float4 ps_menu(float4 p : SV_Position) : SV_Target { return image.Load(int3(floor(p.xy - area.xy), 0)); }

// The region of the background, averaged down.
float4 ps_shrink(float4 p : SV_Position) : SV_Target {
    float2 size; image.GetDimensions(size.x, size.y);
    float n = look.w;
    float2 corner = area.xy + (p.xy - 0.5) * n;
    float3 sum = 0;
    [loop] for (float y = 1; y < n + 1; y += 2)
        [loop] for (float x = 1; x < n + 1; x += 2) {
            float2 at = n < 2 ? corner + 0.5 : corner + float2(x, y);
            at = clamp(at, area.xy + 0.5, area.xy + area.zw - 0.5);
            sum += image.SampleLevel(linear_clamp, at / size, 0).rgb;
        }
    float taps = max(1, ceil(n / 2));
    return float4(sum / (taps * taps), 1);
}

// One direction of the Gaussian, mirrored at the region's edges.
float4 ps_blur(float4 p : SV_Position) : SV_Target {
    int reach = (int)ceil(look.x * 3);
    float3 sum = 0; float total = 0;
    [loop] for (int i = -reach; i <= reach; ++i) {
        float w = exp(-0.5 * i * i / (look.x * look.x));
        float2 at = p.xy + scaled.zw * i;
        at = scaled.xy - abs(scaled.xy - abs(at));
        at = clamp(at, 0.5, scaled.xy - 0.5);
        // Integer steps and reflection preserve texel centres, even at the edges.
        sum += image.Load(int3(at, 0)).rgb * w;
        total += w;
    }
    return float4(sum / total, 1);
}

// The blurred region inside its rounded corners.
float4 ps_glass(float4 p : SV_Position) : SV_Target {
    float2 size; image.GetDimensions(size.x, size.y);
    float2 at = clamp((p.xy - area.xy) * scaled.xy / area.zw, 0.5, scaled.xy - 0.5);
    float3 rgb = image.SampleLevel(linear_clamp, at / size, 0).rgb;
    float2 middle = area.zw * 0.5;
    float r = min(look.y, min(middle.x, middle.y));
    float2 q = abs(p.xy - area.xy - middle) - middle + r;
    float d = length(max(q, 0)) + min(max(q.x, q.y), 0) - r;
    return float4(rgb, saturate(0.5 - d) * look.z);
}
