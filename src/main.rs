use std::path::PathBuf;

use clap::Parser;
use reqwest::{blocking::Client, Url};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use chrono::{DateTime, Utc};

use urlencoding::encode;

const HTML: &'static str = include_str!("index.html");

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// URL of the pipeline, e.g. https://gitlab.company.com/group/repo/-/pipelines/203164
    #[arg(long)]
    pipeline: String,

    /// Gitlab access token.
    #[arg(long)]
    access_token: String,

    /// File to write to.
    #[arg(long)]
    output: PathBuf,
}

#[derive(Deserialize, Debug)]
struct Pipeline {
    pub iid: u64,
}

#[derive(Serialize, Debug)]
struct Query {
    pub query: String,
}

// {
//     "data": {
//       "project": {
//         "pipeline": {
//           "jobs": {
//             "nodes": [
//               {
//                 "name": "test:core-smoke_test.ia",
//                 "startedAt": "2024-02-21T10:57:37Z",
//                 "finishedAt": "2024-02-21T11:02:17Z"
//               },

#[derive(Deserialize, Debug)]
struct PipelineResponse {
    pub data: PipelineData,
}

#[derive(Deserialize, Debug)]
struct PipelineData {
    pub project: PipelineProject,
}

#[derive(Deserialize, Debug)]
struct PipelineProject {
    pub pipeline: PipelinePipeline,
}

#[derive(Deserialize, Debug)]
struct PipelinePipeline {
    pub jobs: PipelineJobs,
}

#[derive(Deserialize, Debug)]
struct PipelineJobs {
    pub nodes: Vec<PipelineNode>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct PipelineNode {
    pub name: String,
    // ID is like gid://gitlab/Ci::Build/2490165 or sometimes gid://gitlab/Ci::Bridge/2490160 (for `test:fpga` - I think that triggers another pipeline)
    pub id: String,
    // These are optional because it's possible the job hasn't started or finished.
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub needs: JobNeeds,
}

#[derive(Deserialize, Debug)]
struct JobNeeds {
    pub nodes: Vec<JobNeedsNode>,
}

#[derive(Deserialize, Debug)]
struct JobNeedsNode {
    // TODO: We should use the ID but how do I convert the Ci::BuildNeed to a Ci::Build?

    // ID like gid://gitlab/Ci::BuildNeed/1373994
    pub id: String,

    // Name of job
    pub name: String,
}

#[derive(Serialize, Debug, Default)]
struct Job {
    /// Pipeline ID.
    pub id: String,

    /// The name of the job.
    pub name: String,

    /// Start time in seconds.
    pub start: i64,

    /// End time in seconds.
    pub finish: i64,

    /// Dependency pipeline IDs.
    pub dependencies: Vec<String>,

    /// True if making this job faster would make the overall pipeline faster.
    pub critical: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let client = Client::new();

    // E.g. https://gitlab.company.com/group/repo/-/pipelines/203164
    let pipeline_url = Url::parse(&cli.pipeline)?;
    let url_path = pipeline_url.path_segments().ok_or(anyhow!("invalid url"))?;
    let url_path2 = url_path.clone();
    let project_path = url_path
        .take_while(|part| *part != "-")
        .collect::<Vec<&str>>()
        .join("/");
    let pipeline_id = url_path2
        .last()
        .ok_or(anyhow!("invalid url"))?
        .parse::<u64>()?;
    let project_path_encoded = encode(&project_path);
    let path = format!("/api/v4/projects/{project_path_encoded}/pipelines/{pipeline_id}");

    println!("Project path: {project_path}");
    println!("Pipeline ID: {pipeline_id}");

    let mut url = pipeline_url.clone();
    url.set_path(&path);

    let resp = client
        .get(url)
        .header("PRIVATE-TOKEN", &cli.access_token)
        .send()?;

    // TODO: This still tries to decode the JSON even on e.g. 401 error.
    let body: Pipeline = resp.json()?;

    let query = format!(
        "
        query {{
            project(fullPath: \"{}\") {{
                pipeline(iid: \"{}\") {{
                    jobs {{
                        nodes {{
                            name
                            id
                            startedAt
                            finishedAt
                            needs {{
                                nodes {{
                                  id
                                  name
                                }}
                            }}
                        }}
                    }}
                }}
            }}
        }}
    ",
        project_path, body.iid,
    );
    dbg!(&project_path, &body.iid);
    let query_json = Query { query };

    let mut url = pipeline_url.clone();
    url.set_path("/api/graphql");

    let resp = client
        .post(url)
        .bearer_auth(&cli.access_token)
        .json(&query_json)
        .send()?;

    let body: PipelineResponse = resp.json()?;

    let job_nodes = &body.data.project.pipeline.jobs.nodes;

    let mut jobs: Vec<Job> = Vec::with_capacity(job_nodes.len());
    // let mut job_id_to_index: HashMap<String, usize> = HashMap::new();

    // Get the minimum start time mentioned in any job.
    let base_time = job_nodes
        .iter()
        .filter_map(|job| job.started_at)
        .min()
        .ok_or(anyhow!("No minimum start time found"))?;

    for job in job_nodes.iter() {
        // Get the job global ID which for some reason can have two different prefixes.
        // let job_id = job
        //     .id
        //     .strip_prefix("gid://gitlab/Ci::Build/")
        //     .or_else(|| job.id.strip_prefix("gid://gitlab/Ci::Bridge/"))
        //     .ok_or_else(|| anyhow!("invalid job id: {}", job.id))?;

        if let (Some(start), Some(finish)) = (job.started_at, job.finished_at) {
            jobs.push(Job {
                // TODO: Use job id
                id: job.name.clone(),
                name: job.name.clone(),
                start: start.signed_duration_since(&base_time).num_seconds(),
                finish: finish.signed_duration_since(&base_time).num_seconds(),
                dependencies: job
                    .needs
                    .nodes
                    .iter()
                    .map(|node| node.name.clone())
                    .collect(),
                critical: false,
            });
        } else {
            eprintln!("Job: {} has not started or finished", job.name);
        }
    }

    // Sort the jobs by start time.
    jobs.sort_by_key(|job| job.start);

    find_critical_jobs(&mut jobs);

    let json = serde_json::to_string_pretty(&jobs)?;

    let output = HTML.replace("/*REPLACE*/exampleJobs/*REPLACE*/", &json);

    std::fs::write(&cli.output, output)?;

    println!("{}", cli.output.display());
    Ok(())
}

// Set critical: true in any job on the critical path.
fn find_critical_jobs(jobs: &mut [Job]) {
    // 1. Find the last job.
    // 2. Of its dependencies, find the one that finished last.
    // 3. Repeat.

    let mut last_job_index = jobs
        .iter()
        .enumerate()
        .max_by_key(|(_, job)| job.finish)
        .map(|(index, _)| index);
    while let Some(i) = last_job_index {
        jobs[i].critical = true;
        last_job_index = jobs
            .iter()
            .enumerate()
            .filter(|(_, job)| jobs[i].dependencies.contains(&job.id))
            .max_by_key(|(_, job)| job.finish)
            .map(|(index, _)| index);
    }
}

/* Query to get needs data

"stages" is like a `build`, `tests`. The thing that is shown in a single icon
in the pipeline overview page.

"groups" must be for matrix jobs.

The questions is how does it distinguish `needs: []` vs just the stages
since it seems to give `needs: []` for jobs that don't actually have that set.

query {
  project(fullPath: "group/repo") {
    id
    pipeline(iid: "33910") {
      id
      stages {
        nodes {
          id
          name
          groups {
            nodes {
              id
              name
              size
              jobs {
                nodes {
                  id
                  name
                  needs {
                    nodes {
                      id
                      name
                    }
                  }
                }
              }
            }
          }
        }
      }
    }
  }
}



*/
