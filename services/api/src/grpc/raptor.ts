import { raptorClient } from './client';

export const planJourney = (request: any): Promise<any> => {
  return new Promise((resolve, reject) => {
    raptorClient.PlanJourney(request, (err: any, response: any) => {
      if (err) return reject(err);
      // Parse the JSON string coming back from Rust
      try {
        resolve(JSON.parse(response.journey_json));
      } catch (e) {
        reject(new Error('Failed to parse RAPTOR response'));
      }
    });
  });
};

export const getLiveDelays = (request: any): Promise<any> => {
  return new Promise((resolve, reject) => {
    raptorClient.GetLiveDelays(request, (err: any, response: any) => {
      if (err) return reject(err);
      try {
        resolve(JSON.parse(response.delays_json));
      } catch (e) {
        reject(new Error('Failed to parse Live Delays response'));
      }
    });
  });
};
